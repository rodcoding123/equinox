use crate::config::LocalEngineConfig;
use anyhow::{Context, Result, anyhow};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, RwLock};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredBackend {
    pub name: String,
    pub endpoint: String,
    pub online: bool,
    pub models: Vec<String>,
    pub latency_ms: u64,
    /// N-M02: Non-secret credential fingerprint (never serialized) so primary & coder lanes
    /// sharing an endpoint with distinct bearer tokens are probed and evaluated independently!
    #[serde(skip, default)]
    pub(crate) cred_fingerprint: u64,
}

/// N-M02: Deterministic non-secret fingerprint for credential-scoped discovery deduplication.
/// Returns `0` for `None` / empty credentials so default unauthenticated probes match `0`.
pub(crate) fn cred_fingerprint(key: Option<&str>) -> u64 {
    let Some(k) = key.map(str::trim).filter(|s| !s.is_empty()) else {
        return 0;
    };
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in k.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    if h == 0 { 1 } else { h }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineRuntimeStatus {
    pub status: String, // "ready" | "loading" | "idle_unloaded" | "offline"
    pub mode: String,
    pub active_endpoint: String,
    pub active_model: String,
    #[serde(default)]
    pub coder_ready: bool,
    /// C10-M03: Server-computed credential-scoped coder backend reachability (never endpoint-only UI scan!).
    #[serde(default)]
    pub coder_online: bool,
    /// C10-M03 + C11-M03: Server-computed credential-scoped literal inventory presence on the coder probe.
    #[serde(default)]
    pub coder_model_present: bool,
    /// C11-M03: True only when an online Magnitude coder endpoint advertises an empty `/models` list
    /// and can intentionally lazy-load the configured model on demand (distinct from literal presence).
    #[serde(default)]
    pub coder_lazy_load_capable: bool,
    pub managed_pid: Option<u32>,
    pub idle_seconds: Option<u64>,
    pub idle_unload_secs: u64,
    pub ple_configured: bool,
    pub discovered_backends: Vec<DiscoveredBackend>,
    pub last_error: Option<String>,
}

struct ManagedProcess {
    child: Child,
    pid: Option<u32>,
    /// M-05: Exact endpoint owned by this managed child so it NEVER contaminates Ollama/Magnitude dispatch!
    endpoint: String,
    /// M-11 + H-06: Exact model & canonical GGUF path launched so startup restarts on mismatch and
    /// uninstall only stops a child belonging to the removed installation!
    model: String,
    model_path: String,
}

struct InnerState {
    managed: Option<ManagedProcess>,
    last_used: Option<Instant>,
    status: String,
    active_endpoint: String,
    active_model: String,
    last_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveGpuLane {
    None,
    Ollama,
    ManagedLlama,
    Magnitude,
    Other,
}

impl ActiveGpuLane {
    fn as_tag(self) -> &'static str {
        match self {
            ActiveGpuLane::None => "none",
            ActiveGpuLane::Ollama => "ollama",
            ActiveGpuLane::ManagedLlama => "managed_llama",
            ActiveGpuLane::Magnitude => "magnitude",
            ActiveGpuLane::Other => "other",
        }
    }

    fn from_tag_strict(s: &str) -> Result<Self> {
        match s.trim() {
            "none" => Ok(ActiveGpuLane::None),
            "ollama" => Ok(ActiveGpuLane::Ollama),
            "managed_llama" => Ok(ActiveGpuLane::ManagedLlama),
            "magnitude" => Ok(ActiveGpuLane::Magnitude),
            "other" => Ok(ActiveGpuLane::Other),
            other => Err(anyhow!("Tag de lane IPC inválida: `{other}`")),
        }
    }
}

/// H-04: Explicit 4-state preload observation — ONLY `ConfirmedAbsent` followed by successful
/// inference in the SAME `ownership_epoch` establishes Equinox ownership! Already-owned resident
/// models return `AlreadyOwned` (never re-inserted after an intervening eviction!), and timeouts /
/// errors / malformed probes produce `Unknown`!
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreloadCheckState {
    ConfirmedAbsent,
    AlreadyOwned,
    ConfirmedExternal,
    Unknown,
}

#[derive(Debug, Clone)]
enum OllamaInventoryProbe {
    Offline,
    Ready(Vec<String>),
    Malformed(String),
    Error(String),
}

struct ResidencyState {
    active_lane: ActiveGpuLane,
    /// C2-H04: Models verified to have been loaded by Equinox, keyed by `(origin_lower, model_lower)`.
    owned_ollama_models: std::collections::HashSet<(String, String)>,
    /// C2-H04: Models observed resident BEFORE Equinox used them (belonging to another application!).
    externally_owned_ollama_models: std::collections::HashSet<(String, String)>,
    /// C2-H04: Preserves the actual Ollama origin (including non-default loopback ports) across transitions.
    last_known_ollama_origin: Option<String>,
    /// F-M07: Tracks every local Ollama native base whose GPU residency has NOT yet been verified
    /// cleanly reconciled (retained across failed evictions even after ownership is cleared!).
    unresolved_ollama_origins: std::collections::HashSet<String>,
    last_reconciled_at: Option<Instant>,
    /// R7/R10/R11: Last Magnitude model confirmed loaded by a succeeded turn (NEVER before inference!).
    last_magnitude_model: Option<String>,
    /// Codex R34 P1 #2: Most recently admitted Magnitude model (even BEFORE post-turn confirmation!)
    /// so an overlapping request for a DIFFERENT model immediately bumps `ownership_epoch` and
    /// prevents a delayed completion of an earlier unconfirmed model from certifying the wrong model!
    last_magnitude_pending_model: Option<String>,
    /// Codex R30 P1 #2: Canonical HTTP origin of the active/resident Magnitude daemon (e.g.
    /// `http://127.0.0.1:10100` or custom `http://127.0.0.1:10101`) so eviction ALWAYS targets
    /// the actual resident Magnitude daemon rather than an incoming Ollama fallback config!
    last_magnitude_origin: Option<String>,
    /// Codex R35 P1 #1: Set of ALL Magnitude daemon origins whose VRAM residency has NOT yet been
    /// confirmed evicted (e.g. when a `chain_reset` or rollback reveals a peer's `:10100` alongside
    /// this manager's retained `:10101`). Every origin in this set MUST be evicted before admitting
    /// an incompatible lane!
    unresolved_magnitude_origins: std::collections::BTreeSet<String>,
    /// Codex R34 P1 #1: Set when IPC state-file loss, chain reset, or same-chain revision rollback
    /// retains a live local Magnitude origin/lane in memory before re-anchoring it durably in IPC.
    retained_magnitude_origin_unpersisted: bool,
    magnitude_confirmed_resident: bool,
    last_magnitude_confirmed_at: Option<Instant>,
    /// Codex R25 P2 #7: Live Magnitude daemon boot identity (`"<id>:<pid>"` from `/health`) recorded
    /// when `magnitude_confirmed_resident` is confirmed so an independent Magnitude service stop or
    /// restart IMMEDIATELY invalidates warm residency and restores the cold-load Step-1 timeout!
    last_magnitude_instance_id: Option<String>,
    /// H-04: Monotonic generation bumped on every eviction/transition so delayed post-inference
    /// calls to `record_ollama_load_succeeded` can NEVER resurrect invalidated Ollama ownership!
    ownership_epoch: u64,
    /// C11-M05: Last cross-process IPC state revision synchronized into this manager's memory so
    /// authoritative removals performed by sibling processes are adopted instead of resurrected!
    last_synced_ipc_revision: u64,
    /// Monotonic per-chain revision high-water marks (NEVER cleared when the IPC state file
    /// disappears!) so a rollback sequence (`Chain A rev 12 -> missing file -> restored Chain A
    /// rev 8 -> Chain A rev 9`) can NEVER resurrect historical `owned_ollama_models` below `12`!
    max_observed_ipc_revision_by_chain: std::collections::BTreeMap<Option<String>, u64>,
    /// R15: Per-write 128-bit UUID nonce from the last synced IPC state file so delete-and-recreate
    /// ABA resets reusing the same `(lane, state_revision)` can NEVER preserve stale residency state!
    last_synced_ipc_nonce: Option<String>,
    /// R16: Persistent chain UUID for the active IPC state file lineage (preserved across normal writes,
    /// freshly minted only when starting a new state file chain after absence/deletion).
    last_synced_ipc_chain_id: Option<String>,
    /// R21: Set when the IPC state file disappeared after a prior sync so ANY recreated file
    /// (even with matching revision or pre-upgrade None/None fields) forces `chain_reset = true`
    /// and retains `unresolved_ollama_origins` / `last_known_ollama_origin` fail-closed.
    ipc_state_lost: bool,
    /// R22: Tracks whether this manager has ever synchronized an on-disk IPC state record, so
    /// legacy v2 records with omitted `state_revision: 0` never repeat `was_initial_sync = true`.
    has_synced_ipc: bool,
    /// R22: Set when `chain_reset` or missing-file purge retains `unresolved_ollama_origins` in
    /// memory before persisting them to disk; cleared ONLY by `commit_ipc_sync` once persisted!
    retained_origins_unpersisted: bool,
    /// C12-M04: Per-origin incarnation numbers synchronized from IPC state so remove-then-readd
    /// transitions across skipped IPC revisions invalidate stale in-memory Ollama ownership!
    synced_origin_generations: std::collections::BTreeMap<String, u64>,
    /// Codex R37 P1 #2: Most recently observed cross-process managed `llama-server` PID & pending
    /// startup owner so IPC state-file loss, chain reset, or same-chain revision rollback can NEVER
    /// erase a live foreign `llama-server` owner and allow Magnitude/Ollama to start alongside it!
    last_observed_managed_pid: Option<u32>,
    last_observed_startup_pending_owner_pid: Option<u32>,
    last_observed_startup_pending_bin_name: Option<String>,
    retained_managed_owner_unpersisted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GpuIpcStateRecord {
    version: u32,
    lane: String,
    #[serde(default)]
    managed_pid: Option<u32>,
    /// F-M01: Persisted BEFORE `cmd.spawn()` so a daemon crash between process creation and PID
    /// publication leaves a durable pending-startup marker that blocks unsafe concurrent spawns!
    #[serde(default, skip_serializing_if = "Option::is_none")]
    startup_pending_owner_pid: Option<u32>,
    /// F-M01: Exact executable basename recorded alongside `startup_pending_owner_pid` so custom
    /// managed binaries (e.g. `llama-custom.exe`) are also detected during orphan reconciliation!
    #[serde(default, skip_serializing_if = "Option::is_none")]
    startup_pending_bin_name: Option<String>,
    /// C10-M04: Persisted set of local Ollama native origins whose VRAM residency has not yet been
    /// verified cleanly empty, surviving daemon restarts and cross-process transitions!
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unresolved_ollama_origins: Vec<String>,
    /// C11-M05: Strictly monotonic revision bumped on every authoritative IPC state write.
    #[serde(default)]
    state_revision: u64,
    /// C12-M04: Strictly monotonic per-origin incarnation counters bumped on every add, removal,
    /// or eviction transition of an Ollama origin so skipped IPC revisions can NEVER leave stale
    /// local ownership intact after remove-then-readd!
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    ollama_origin_generations: std::collections::BTreeMap<String, u64>,
    /// R2-WDDM: Persisted Equinox-owned Ollama `(origin, model)` pairs so a restarted daemon can
    /// safely evict its OWN lingering Ollama models when switching to Magnitude while still
    /// protecting truly external third-party Ollama models!
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    owned_ollama_models: Vec<(String, String)>,
    /// R15: Fresh UUID minted on every authoritative IPC state write to defeat delete-and-recreate ABA.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state_nonce: Option<String>,
    /// R16: Persistent UUID identifying this IPC state file lineage across normal writes; changes on delete-and-recreate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state_chain_id: Option<String>,
    /// Cross-process Unix timestamp (seconds) of the last confirmed successful Magnitude inference turn.
    /// Allows sibling `equinox mcp` processes and restarted daemons to preserve warm Magnitude VRAM
    /// instead of evicting it for short Ollama helper calls. Cleared on any transition away from Magnitude.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_magnitude_used_unix_secs: Option<u64>,
    /// Codex R30 P1 #2: Canonical HTTP origin of the active Magnitude daemon persisted across processes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_magnitude_origin: Option<String>,
    /// Codex R30 P2 #9: Active/confirmed Magnitude model name persisted across processes so sibling
    /// model switches (`A -> B`) invalidate stale cross-process warm timestamps cleanly!
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_magnitude_model: Option<String>,
    /// Codex R35 P1 #1: Persisted union of ALL unresolved Magnitude origins (e.g. after chain reset
    /// or rollback reconciling two distinct live origins `:10101` and `:10100`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unresolved_magnitude_origins: Vec<String>,
}

/// C2-H03 + H-03 + M1 + F-M01 + C10-M04 + C11-M05 + C12-M04: Crash-consistent cross-process GPU
/// ownership coordinator. Keeps a stable advisory lockfile (`gpu_residency.lock`, NEVER truncated!)
/// separate from an atomically replaced state record (`gpu_residency.lock.state.json`), persists a
/// startup-pending owner marker BEFORE spawning a managed child, reconciles versioned +
/// incarnation-tracked unresolved Ollama origins across processes, and FAILS CLOSED on corruption!
struct CrossProcessGpuLock {
    file: std::fs::File,
    state_path: std::path::PathBuf,
    observed_lane: ActiveGpuLane,
    observed_managed_pid: Option<u32>,
    observed_startup_pending_owner_pid: Option<u32>,
    observed_startup_pending_bin_name: Option<String>,
    observed_unresolved_ollama_origins: Vec<String>,
    observed_state_revision: u64,
    observed_state_nonce: Option<String>,
    observed_state_chain_id: Option<String>,
    observed_ollama_origin_generations: std::collections::BTreeMap<String, u64>,
    observed_owned_ollama_models: Vec<(String, String)>,
    observed_last_magnitude_used_unix_secs: Option<u64>,
    observed_last_magnitude_origin: Option<String>,
    observed_last_magnitude_model: Option<String>,
    observed_unresolved_magnitude_origins: Vec<String>,
    observed_has_state_file: bool,
}

/// C12-M04 + R15 + R16 + R17 + R19: Records that `w` is fully synchronized with the IPC state just persisted by `lk`.
fn commit_ipc_sync(w: &mut ResidencyState, lk: &CrossProcessGpuLock) {
    if lk.observed_lane != ActiveGpuLane::Magnitude
        && (w.active_lane == ActiveGpuLane::Magnitude
            || w.magnitude_confirmed_resident
            || w.last_magnitude_model.is_some()
            || w.last_magnitude_pending_model.is_some()
            || w.last_magnitude_confirmed_at.is_some())
    {
        let should_bump_epoch =
            w.magnitude_confirmed_resident || w.active_lane == ActiveGpuLane::Magnitude;
        w.magnitude_confirmed_resident = false;
        w.last_magnitude_model = None;
        w.last_magnitude_pending_model = None;
        w.last_magnitude_confirmed_at = None;
        w.last_magnitude_instance_id = None;
        if should_bump_epoch {
            w.ownership_epoch = w.ownership_epoch.wrapping_add(1);
        }
    }
    let all_mag_persisted = w.unresolved_magnitude_origins.iter().all(|o| {
        lk.observed_unresolved_magnitude_origins.iter().any(|po| po == o)
            || (lk.observed_lane == ActiveGpuLane::Magnitude
                && lk.observed_last_magnitude_origin.as_deref() == Some(o.as_str()))
    });
    if all_mag_persisted
        && ((lk.observed_lane == ActiveGpuLane::Magnitude
            && lk.observed_last_magnitude_origin == w.last_magnitude_origin)
            || (w.last_magnitude_origin.is_none()
                && w.unresolved_magnitude_origins.is_empty()
                && w.active_lane != ActiveGpuLane::Magnitude))
    {
        w.retained_magnitude_origin_unpersisted = false;
    }
    w.last_synced_ipc_revision = lk.observed_state_revision;
    let chain_hwm = w
        .max_observed_ipc_revision_by_chain
        .entry(lk.observed_state_chain_id.clone())
        .or_insert(0);
    *chain_hwm = (*chain_hwm).max(lk.observed_state_revision);
    w.last_synced_ipc_nonce = lk.observed_state_nonce.clone();
    w.last_synced_ipc_chain_id = lk.observed_state_chain_id.clone();
    w.ipc_state_lost = false;
    w.has_synced_ipc = true;
    if w.unresolved_ollama_origins
        .iter()
        .all(|o| lk.observed_unresolved_ollama_origins.iter().any(|po| po == o))
    {
        w.retained_origins_unpersisted = false;
    }
    w.synced_origin_generations = lk.observed_ollama_origin_generations.clone();
    w.last_observed_managed_pid = lk.observed_managed_pid;
    w.last_observed_startup_pending_owner_pid = lk.observed_startup_pending_owner_pid;
    w.last_observed_startup_pending_bin_name = lk.observed_startup_pending_bin_name.clone();
    w.retained_managed_owner_unpersisted = false;
}

/// C11-M05 + C12-M04 + R15 + R16 + R17 + R19 + R22: Reconciles in-memory `ResidencyState` against
/// the authoritative versioned IPC state record held under exclusive lock, returning `true` when IPC
/// diverged (lane/revision/nonce/chain reset or missing state file) so callers always re-reconcile!
fn sync_residency_from_authoritative_ipc(w: &mut ResidencyState, lk: &CrossProcessGpuLock) -> bool {
    // R17/R19/R24 + Codex R34 P1 #1: Compute revision rollback & chain-reset predicates BEFORE
    // mutating any Magnitude lane/origin state so a restored older IPC snapshot can NEVER erase a
    // live resident Magnitude origin!
    let was_initial_sync = !w.has_synced_ipc;
    let prev_chain_hwm = w
        .max_observed_ipc_revision_by_chain
        .get(&lk.observed_state_chain_id)
        .copied()
        .unwrap_or(0);
    // R19: A valid pre-upgrade v2 IPC state record has `(state_nonce: None, state_chain_id: None)`.
    // Re-syncing that EXACT unchanged record at the same revision must NOT be mistaken for a chain reset!
    let pre_upgrade_same_rev = lk.observed_has_state_file
        && !was_initial_sync
        && !w.ipc_state_lost
        && lk.observed_state_revision == w.last_synced_ipc_revision
        && lk.observed_state_nonce.is_none()
        && w.last_synced_ipc_nonce.is_none()
        && lk.observed_state_chain_id.is_none()
        && w.last_synced_ipc_chain_id.is_none();
    let nonce_diverged = !was_initial_sync
        && !pre_upgrade_same_rev
        && (lk.observed_state_nonce.is_none() || lk.observed_state_nonce != w.last_synced_ipc_nonce);
    let chain_reset = w.ipc_state_lost
        || (!was_initial_sync
            && !pre_upgrade_same_rev
            && (lk.observed_state_chain_id.is_none()
                || lk.observed_state_chain_id != w.last_synced_ipc_chain_id));
    let strict_rev_advance = lk.observed_state_revision > prev_chain_hwm;
    let is_ipc_rollback = lk.observed_has_state_file
        && !was_initial_sync
        && !pre_upgrade_same_rev
        && ((lk.observed_state_chain_id == w.last_synced_ipc_chain_id
            && lk.observed_state_revision < w.last_synced_ipc_revision)
            || lk.observed_state_revision < prev_chain_hwm
            || (nonce_diverged && !chain_reset && !strict_rev_advance));

    let ipc_identity_diverged = if lk.observed_has_state_file {
        lk.observed_state_revision != w.last_synced_ipc_revision
            || lk.observed_state_nonce.is_none()
            || lk.observed_state_nonce != w.last_synced_ipc_nonce
            || lk.observed_state_chain_id.is_none()
            || lk.observed_state_chain_id != w.last_synced_ipc_chain_id
    } else {
        true
    };
    let magnitude_ipc_diverged =
        ipc_identity_diverged || lk.observed_lane != ActiveGpuLane::Magnitude;
    if magnitude_ipc_diverged
        && (w.active_lane == ActiveGpuLane::Magnitude
            || w.magnitude_confirmed_resident
            || w.last_magnitude_model.is_some()
            || w.last_magnitude_pending_model.is_some()
            || w.last_magnitude_confirmed_at.is_some())
    {
        let should_bump_epoch =
            w.magnitude_confirmed_resident || w.active_lane == ActiveGpuLane::Magnitude;
        w.magnitude_confirmed_resident = false;
        w.last_magnitude_model = None;
        w.last_magnitude_pending_model = None;
        w.last_magnitude_confirmed_at = None;
        w.last_magnitude_instance_id = None;
        if should_bump_epoch {
            w.ownership_epoch = w.ownership_epoch.wrapping_add(1);
        }
    }
    // Codex R31 P1 #3 + R32 P1 #1 + R33 P1 #3 + R34 P1 #1 + R35 P1 #1 + R36 P2 #10:
    // - Handle an unchanged, matching IPC identity (`!ipc_identity_diverged && !was_initial_sync
    //   && !retain_unresolved_fail_closed && !retained_magnitude_origin_unpersisted`) as a clean
    //   no-op so re-entering the slow path after the 5s fast-path window NEVER triggers recovery,
    //   NEVER pollutes `unresolved_magnitude_origins`, and NEVER clears warm Magnitude evidence!
    // - Only adopt an authoritative FORWARD IPC state update (`!is_ipc_rollback && !chain_reset
    //   && !retained_magnitude_origin_unpersisted && (was_initial_sync || strict_rev_advance)`)
    //   for Magnitude origin/lane clearing!
    // - On IPC state-file disappearance, chain reset, or same-chain revision rollback, preserve the
    //   UNION of BOTH locally retained AND IPC-observed Magnitude origins in
    //   `w.unresolved_magnitude_origins` so re-anchoring NEVER overwrites a sibling process's
    //   different live Magnitude origin (e.g. `:10100` vs `:10101`)!
    let retain_unresolved_fail_closed = chain_reset || is_ipc_rollback;
    let unchanged_ipc_identity = lk.observed_has_state_file
        && !was_initial_sync
        && !ipc_identity_diverged
        && !retain_unresolved_fail_closed
        && !w.retained_magnitude_origin_unpersisted;
    let mut auth_mag_origins: std::collections::BTreeSet<String> = lk
        .observed_unresolved_magnitude_origins
        .iter()
        .cloned()
        .collect();
    if lk.observed_lane == ActiveGpuLane::Magnitude {
        if let Some(ref obs_orig) = lk.observed_last_magnitude_origin {
            auth_mag_origins.insert(obs_orig.clone());
        } else if lk.observed_has_state_file && auth_mag_origins.is_empty() {
            auth_mag_origins.insert("http://127.0.0.1:10100".to_string());
        }
    }
    let has_local_mag = !w.unresolved_magnitude_origins.is_empty()
        || w.last_magnitude_origin.is_some()
        || w.active_lane == ActiveGpuLane::Magnitude;
    let authoritative_mag_forward = lk.observed_has_state_file
        && !retain_unresolved_fail_closed
        && !w.retained_magnitude_origin_unpersisted
        && (was_initial_sync || strict_rev_advance);
    if unchanged_ipc_identity {
        // Exact matching IPC revision, nonce, and chain_id with no pending unpersisted recovery:
        // preserve healthy warm residency cleanly without injecting the current origin into unresolved!
        w.unresolved_magnitude_origins = lk
            .observed_unresolved_magnitude_origins
            .iter()
            .cloned()
            .collect();
        if lk.observed_lane == ActiveGpuLane::Magnitude {
            w.last_magnitude_origin = lk.observed_last_magnitude_origin.clone();
        }
    } else if authoritative_mag_forward {
        w.unresolved_magnitude_origins = lk
            .observed_unresolved_magnitude_origins
            .iter()
            .cloned()
            .collect();
        if lk.observed_lane == ActiveGpuLane::Magnitude {
            w.last_magnitude_origin = lk.observed_last_magnitude_origin.clone();
        } else {
            w.last_magnitude_origin = None;
            w.last_magnitude_pending_model = None;
            if w.active_lane == ActiveGpuLane::Magnitude {
                w.active_lane = lk.observed_lane;
            }
        }
    } else if has_local_mag || !auth_mag_origins.is_empty() {
        if let Some(ref local_orig) = w.last_magnitude_origin {
            w.unresolved_magnitude_origins.insert(local_orig.clone());
        } else if w.active_lane == ActiveGpuLane::Magnitude
            && w.unresolved_magnitude_origins.is_empty()
        {
            w.unresolved_magnitude_origins
                .insert("http://127.0.0.1:10100".to_string());
        }
        w.unresolved_magnitude_origins.extend(auth_mag_origins);
        if w.last_magnitude_origin.is_none() {
            w.last_magnitude_origin = w.unresolved_magnitude_origins.iter().next().cloned();
        }
        w.retained_magnitude_origin_unpersisted = true;
    }
    // Codex R37 P1 #2: Preserve live foreign managed `llama-server` PID & pending-startup owner
    // across IPC loss, chain resets, or same-chain rollbacks! Only adopt authoritative clears on
    // verified forward/unchanged IPC sync.
    let authoritative_managed_forward = lk.observed_has_state_file
        && !retain_unresolved_fail_closed
        && !w.retained_managed_owner_unpersisted
        && (was_initial_sync || unchanged_ipc_identity || strict_rev_advance);
    if authoritative_managed_forward {
        w.last_observed_managed_pid = lk.observed_managed_pid;
        w.last_observed_startup_pending_owner_pid = lk.observed_startup_pending_owner_pid;
        w.last_observed_startup_pending_bin_name = lk.observed_startup_pending_bin_name.clone();
    } else {
        // Codex R38 P1 #2: NEVER let a rolled-back dead/stale managed PID overwrite a previously
        // observed LIVE managed PID, and NEVER let a rolled-back pending owner overwrite a
        // previously observed pending startup owner!
        let prev_live_managed = w
            .last_observed_managed_pid
            .filter(|pid| is_os_pid_alive(*pid));
        let obs_live_managed = lk
            .observed_managed_pid
            .filter(|pid| is_os_pid_alive(*pid));
        if let Some(prev_pid) = prev_live_managed {
            if lk.observed_managed_pid != Some(prev_pid) {
                w.retained_managed_owner_unpersisted = true;
            }
            w.last_observed_managed_pid = Some(prev_pid);
        } else if let Some(obs_pid) = obs_live_managed {
            w.last_observed_managed_pid = Some(obs_pid);
        } else {
            w.last_observed_managed_pid = None;
        }
        if let Some(prev_pend) = w.last_observed_startup_pending_owner_pid {
            if lk.observed_startup_pending_owner_pid != Some(prev_pend) {
                w.retained_managed_owner_unpersisted = true;
            }
        } else if let Some(pend_pid) = lk.observed_startup_pending_owner_pid {
            w.last_observed_startup_pending_owner_pid = Some(pend_pid);
            w.last_observed_startup_pending_bin_name =
                lk.observed_startup_pending_bin_name.clone();
        }
    }
    if lk.observed_has_state_file
        && (lk.observed_state_revision > w.last_synced_ipc_revision
            || was_initial_sync
            || nonce_diverged
            || chain_reset)
    {
        let auth_set: std::collections::HashSet<String> = lk
            .observed_unresolved_ollama_origins
            .iter()
            .cloned()
            .collect();
        let revision_advanced =
            lk.observed_state_revision > w.last_synced_ipc_revision || nonce_diverged || chain_reset;
        let is_origin_invalidated = |origin: &str| -> bool {
            if retain_unresolved_fail_closed || !auth_set.contains(origin) {
                return true;
            }
            if revision_advanced {
                // R16: On a nonce divergence without strictly advancing revision, generation
                // counters may have restarted at 1 — fail closed!
                if nonce_diverged && lk.observed_state_revision <= w.last_synced_ipc_revision {
                    return true;
                }
                // Continuity through skipped IPC revisions requires matching non-zero incarnation
                // generation; missing or changed generation invalidates local ownership fail-closed!
                let ipc_gen = lk.observed_ollama_origin_generations.get(origin).copied();
                let local_gen = w.synced_origin_generations.get(origin).copied();
                match (ipc_gen, local_gen) {
                    (Some(ig), Some(lg)) if ig > 0 && ig == lg => false,
                    _ => true,
                }
            } else {
                false
            }
        };

        let mut invalidated_origins: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (o, _) in &w.owned_ollama_models {
            if is_origin_invalidated(o) {
                invalidated_origins.insert(o.clone());
            }
        }
        for (o, _) in &w.externally_owned_ollama_models {
            if is_origin_invalidated(o) {
                invalidated_origins.insert(o.clone());
            }
        }
        for o in &w.unresolved_ollama_origins {
            if is_origin_invalidated(o) {
                invalidated_origins.insert(o.clone());
            }
        }
        if let Some(ref last_o) = w.last_known_ollama_origin {
            if is_origin_invalidated(last_o) {
                invalidated_origins.insert(last_o.clone());
            }
        }

        // Codex R35 P1 #2: Treat same-chain IPC rollback (`is_ipc_rollback`) identically to
        // `chain_reset` for unresolved Ollama origin retention — invalidating owned model caches
        // while preserving `unresolved_ollama_origins` + `last_known_ollama_origin` fail-closed!
        if retain_unresolved_fail_closed
            && (!w.unresolved_ollama_origins.is_empty() || w.last_known_ollama_origin.is_some())
        {
            w.retained_origins_unpersisted = true;
        }
        if !invalidated_origins.is_empty() {
            w.owned_ollama_models
                .retain(|(o, _)| !invalidated_origins.contains(o));
            w.externally_owned_ollama_models
                .retain(|(o, _)| !invalidated_origins.contains(o));
            // R20/R22 + Codex R35 P1 #2: On `chain_reset`, `is_ipc_rollback`, or while retained
            // origins have not yet been persisted to disk, retain `last_known_ollama_origin` and
            // `unresolved_ollama_origins` fail-closed for mandatory-empty verification!
            if !retain_unresolved_fail_closed
                && !w.retained_origins_unpersisted
                && w.last_known_ollama_origin
                    .as_ref()
                    .map(|o| invalidated_origins.contains(o))
                    .unwrap_or(false)
            {
                w.last_known_ollama_origin = None;
            }
            w.ownership_epoch = w.ownership_epoch.wrapping_add(1);
        }
        if retain_unresolved_fail_closed || w.retained_origins_unpersisted {
            w.unresolved_ollama_origins.extend(auth_set.iter().cloned());
        } else {
            w.unresolved_ollama_origins = auth_set.clone();
        }
        // R2-WDDM + Cross-Process Authoritative Model-Level Reconciliation:
        // Require EITHER initial sync OR a revision STRICTLY ABOVE the persistent per-chain
        // high-water mark (`> max_observed_ipc_revision_by_chain[chain]`) with no `chain_reset`
        // before adopting persisted ownership! Preserving the per-chain map across missing-file
        // purges ensures BOTH direct rollback (`12 -> 8 -> 9`) AND disappear-then-restore rollback
        // (`Chain A rev 12 -> missing -> restored Chain A rev 8 -> Chain A rev 9`) refuse stale ownership!
        if !chain_reset && (was_initial_sync || strict_rev_advance) {
            let prev_owned = w.owned_ollama_models.clone();
            w.owned_ollama_models.retain(|(o, _)| !auth_set.contains(o));
            for (o, m) in &lk.observed_owned_ollama_models {
                if auth_set.contains(o)
                    && w.unresolved_ollama_origins.contains(o)
                    && !w
                        .externally_owned_ollama_models
                        .iter()
                        .any(|(eo, em)| eo == o && ollama_model_matches(em, m))
                {
                    w.owned_ollama_models.insert((o.clone(), m.clone()));
                }
            }
            if w.owned_ollama_models != prev_owned {
                w.ownership_epoch = w.ownership_epoch.wrapping_add(1);
            }
        }
        w.synced_origin_generations = lk.observed_ollama_origin_generations.clone();
        w.last_synced_ipc_revision = lk.observed_state_revision;
        let chain_hwm = w
            .max_observed_ipc_revision_by_chain
            .entry(lk.observed_state_chain_id.clone())
            .or_insert(0);
        *chain_hwm = (*chain_hwm).max(lk.observed_state_revision);
        w.last_synced_ipc_nonce = lk.observed_state_nonce.clone();
        w.last_synced_ipc_chain_id = lk.observed_state_chain_id.clone();
        w.ipc_state_lost = false;
        w.has_synced_ipc = true;
    } else if !lk.observed_has_state_file && !was_initial_sync {
        // R16/R20/R21/R22: State file disappeared after a prior sync — purge cached model ownership
        // fail-closed while preserving `last_synced_ipc_revision` AND `max_observed_ipc_revision_by_chain`,
        // setting `ipc_state_lost`, marking retained origins unpersisted, and retaining
        // `unresolved_ollama_origins` / `last_known_ollama_origin` so ANY recreated state file forces
        // mandatory-empty verification and restored older chains can NEVER re-adopt historical ownership!
        if !w.unresolved_ollama_origins.is_empty() || w.last_known_ollama_origin.is_some() {
            w.retained_origins_unpersisted = true;
        }
        w.owned_ollama_models.clear();
        w.externally_owned_ollama_models.clear();
        w.synced_origin_generations.clear();
        w.last_synced_ipc_nonce = None;
        w.last_synced_ipc_chain_id = None;
        w.ipc_state_lost = true;
        w.ownership_epoch = w.ownership_epoch.wrapping_add(1);
    } else if !lk.observed_unresolved_ollama_origins.is_empty() {
        for origin in &lk.observed_unresolved_ollama_origins {
            w.unresolved_ollama_origins.insert(origin.clone());
        }
    }
    if ipc_identity_diverged || chain_reset || !lk.observed_has_state_file || is_ipc_rollback {
        w.last_reconciled_at = None;
    }
    magnitude_ipc_diverged || chain_reset || !lk.observed_has_state_file || is_ipc_rollback
}

fn is_os_pid_alive(pid: u32) -> bool {
    let mut sys = sysinfo::System::new();
    let spid = sysinfo::Pid::from_u32(pid);
    sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[spid]), true);
    sys.process(spid).is_some()
}

/// F-M01: Matches an OS process basename against the recorded `startup_pending_bin_name`
/// (falling back to `llama-server` / `llama-server.exe` ONLY when no explicit binary name was recorded).
fn process_name_matches_managed(proc_name: &str, expected_bin_name: Option<&str>) -> bool {
    let name = proc_name.trim().to_ascii_lowercase();
    let name_stem = name.strip_suffix(".exe").unwrap_or(&name);
    let expected_lower = expected_bin_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            std::path::Path::new(s)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(s)
                .to_ascii_lowercase()
        });
    if let Some(exp) = expected_lower {
        let exp_stem = exp.strip_suffix(".exe").unwrap_or(&exp);
        return name == exp || name_stem == exp_stem;
    }
    name == "llama-server" || name == "llama-server.exe"
}

/// F-M01: Checks whether the recorded managed binary (e.g. `llama-custom.exe`, or default `llama-server`)
/// is alive when reconciling an interrupted startup-pending marker left by a dead Equinox process!
fn has_live_managed_process(expected_bin_name: Option<&str>) -> bool {
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    sys.processes().values().any(|p| {
        if process_name_matches_managed(&p.name().to_string_lossy(), expected_bin_name) {
            return true;
        }
        // On Linux, /proc/<pid>/comm (`p.name()`) truncates executable names to 15 bytes.
        if let Some(exe_name) = p.exe().and_then(|e| e.file_name()).and_then(|n| n.to_str()) {
            if process_name_matches_managed(exe_name, expected_bin_name) {
                return true;
            }
        }
        if let Some(argv0_name) = p
            .cmd()
            .first()
            .and_then(|a| std::path::Path::new(a).file_name())
            .and_then(|n| n.to_str())
        {
            if process_name_matches_managed(argv0_name, expected_bin_name) {
                return true;
            }
        }
        false
    })
}

impl CrossProcessGpuLock {
    pub(crate) fn state_path_for(lock_path: &std::path::Path) -> std::path::PathBuf {
        let fname = lock_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("gpu_residency.lock");
        let state_name = format!("{fname}.state.json");
        lock_path.with_file_name(state_name)
    }

    fn read_state_strict(
        state_path: &std::path::Path,
        lock_file: &mut std::fs::File,
    ) -> Result<(
        ActiveGpuLane,
        Option<u32>,
        Option<u32>,
        Option<String>,
        Vec<String>,
        u64,
        Option<String>,
        Option<String>,
        std::collections::BTreeMap<String, u64>,
        Vec<(String, String)>,
        Option<u64>,
        Option<String>,
        Option<String>,
        Vec<String>,
        bool,
    )> {
        use std::io::{Read, Seek, SeekFrom};
        match std::fs::read_to_string(state_path) {
            Ok(raw) => {
                let rec: GpuIpcStateRecord = serde_json::from_str(&raw).with_context(|| {
                    format!(
                        "Estado IPC de GPU corrompido em {} (fail-closed).",
                        state_path.display()
                    )
                })?;
                if rec.version != 2 {
                    return Err(anyhow!(
                        "Versão de estado IPC de GPU não suportada ({}) em {} (fail-closed).",
                        rec.version,
                        state_path.display()
                    ));
                }
                let lane = ActiveGpuLane::from_tag_strict(&rec.lane)?;
                if rec.managed_pid == Some(0) || rec.startup_pending_owner_pid == Some(0) {
                    return Err(anyhow!(
                        "PID gerenciado inválido (0) em {} (fail-closed).",
                        state_path.display()
                    ));
                }
                let mut unresolved: Vec<String> = rec
                    .unresolved_ollama_origins
                    .into_iter()
                    .filter_map(|o| {
                        LocalEngineConfig::canonicalize_native_ollama_base(&o)
                            .or_else(|| {
                                let t = o.trim().trim_end_matches('/').to_string();
                                (!t.is_empty()).then_some(t)
                            })
                    })
                    .collect();
                unresolved.sort_unstable();
                unresolved.dedup();
                let mut origin_gens: std::collections::BTreeMap<String, u64> =
                    std::collections::BTreeMap::new();
                for (raw_o, g) in rec.ollama_origin_generations {
                    let canon = LocalEngineConfig::canonicalize_native_ollama_base(&raw_o)
                        .or_else(|| {
                            let t = raw_o.trim().trim_end_matches('/').to_string();
                            (!t.is_empty()).then_some(t)
                        });
                    if let Some(o) = canon {
                        let entry = origin_gens.entry(o).or_insert(0);
                        if g > *entry {
                            *entry = g;
                        }
                    }
                }
                let mut owned_models: Vec<(String, String)> = rec
                    .owned_ollama_models
                    .into_iter()
                    .filter_map(|(raw_o, raw_m)| {
                        let o = LocalEngineConfig::canonicalize_native_ollama_base(&raw_o).or_else(
                            || {
                                let t = raw_o.trim().trim_end_matches('/').to_string();
                                (!t.is_empty()).then_some(t)
                            },
                        )?;
                        let m = raw_m.trim().to_ascii_lowercase();
                        (!m.is_empty()).then_some((o, m))
                    })
                    .collect();
                owned_models.sort_unstable();
                owned_models.dedup();
                let state_nonce = rec.state_nonce.filter(|s| !s.trim().is_empty());
                let state_chain_id = rec.state_chain_id.filter(|s| !s.trim().is_empty());
                let last_mag_ts = if lane == ActiveGpuLane::Magnitude {
                    rec.last_magnitude_used_unix_secs.filter(|&ts| ts > 0)
                } else {
                    None
                };
                let last_mag_origin = if lane == ActiveGpuLane::Magnitude {
                    rec.last_magnitude_origin.filter(|s| !s.trim().is_empty())
                } else {
                    None
                };
                let last_mag_model = if lane == ActiveGpuLane::Magnitude {
                    rec.last_magnitude_model
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty())
                } else {
                    None
                };
                let mut unresolved_mag: Vec<String> = rec
                    .unresolved_magnitude_origins
                    .into_iter()
                    .filter_map(|o| {
                        let t = o.trim().trim_end_matches('/').to_string();
                        (!t.is_empty()).then_some(t)
                    })
                    .collect();
                unresolved_mag.sort_unstable();
                unresolved_mag.dedup();
                return Ok((
                    lane,
                    rec.managed_pid,
                    rec.startup_pending_owner_pid,
                    rec.startup_pending_bin_name,
                    unresolved,
                    rec.state_revision,
                    state_nonce,
                    state_chain_id,
                    origin_gens,
                    owned_models,
                    last_mag_ts,
                    last_mag_origin,
                    last_mag_model,
                    unresolved_mag,
                    true,
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(anyhow!(
                    "Falha ao ler estado IPC de GPU em {} (fail-closed): {e}",
                    state_path.display()
                ));
            }
        }

        // Legacy fallback when migrating from pre-Cycle-8 combined lockfile (strict parse — fails closed on corruption!)
        lock_file
            .seek(SeekFrom::Start(0))
            .context("Falha ao reposicionar lockfile IPC de GPU (fail-closed)")?;
        let mut legacy = String::new();
        lock_file
            .read_to_string(&mut legacy)
            .context("Falha ao ler lockfile IPC de GPU (fail-closed)")?;
        if legacy.trim().is_empty() {
            return Ok((
                ActiveGpuLane::None,
                None,
                None,
                None,
                Vec::new(),
                0,
                None,
                None,
                std::collections::BTreeMap::new(),
                Vec::new(),
                None,
                None,
                None,
                Vec::new(),
                false,
            ));
        }
        let mut lane = None;
        let mut managed_pid = None;
        for raw_line in legacy.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(tag) = line.strip_prefix("lane=") {
                lane = Some(ActiveGpuLane::from_tag_strict(tag)?);
            } else if let Some(pid_s) = line.strip_prefix("managed_pid=") {
                let parsed = pid_s.trim().parse::<u32>().with_context(|| {
                    format!("PID gerenciado inválido (`{pid_s}`) no lockfile IPC (fail-closed)")
                })?;
                if parsed == 0 {
                    return Err(anyhow!("PID gerenciado 0 inválido no lockfile IPC (fail-closed)"));
                }
                managed_pid = Some(parsed);
            } else {
                return Err(anyhow!(
                    "Linha desconhecida/corrompida (`{line}`) no lockfile IPC de GPU (fail-closed)"
                ));
            }
        }
        let lane = lane.ok_or_else(|| {
            anyhow!("Lockfile IPC legado sem campo obrigatório `lane=` (fail-closed)")
        })?;
        Ok((
            lane,
            managed_pid,
            None,
            None,
            Vec::new(),
            0,
            None,
            None,
            std::collections::BTreeMap::new(),
            Vec::new(),
            None,
            None,
            None,
            Vec::new(),
            false,
        ))
    }

    fn set_unresolved_magnitude_origins(&mut self, origins: &std::collections::BTreeSet<String>) {
        let mut v: Vec<String> = origins
            .iter()
            .filter_map(|o| {
                let t = o.trim().trim_end_matches('/').to_string();
                (!t.is_empty()).then_some(t)
            })
            .collect();
        v.sort_unstable();
        v.dedup();
        self.observed_unresolved_magnitude_origins = v;
    }

    fn set_last_magnitude_used_unix_secs(&mut self, ts: Option<u64>) {
        self.observed_last_magnitude_used_unix_secs = ts.filter(|&v| v > 0);
    }

    fn set_last_magnitude_origin(&mut self, origin: Option<String>) {
        self.observed_last_magnitude_origin = origin
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty());
    }

    fn set_last_magnitude_model(&mut self, model: Option<String>) {
        self.observed_last_magnitude_model = model
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
    }

    fn set_owned_ollama_models(
        &mut self,
        owned: &std::collections::HashSet<(String, String)>,
    ) {
        let mut list: Vec<(String, String)> = owned
            .iter()
            .filter_map(|(raw_o, raw_m)| {
                let o = LocalEngineConfig::canonicalize_native_ollama_base(raw_o).or_else(|| {
                    let t = raw_o.trim().trim_end_matches('/').to_string();
                    (!t.is_empty()).then_some(t)
                })?;
                let m = raw_m.trim().to_ascii_lowercase();
                (!m.is_empty()).then_some((o, m))
            })
            .collect();
        list.sort_unstable();
        list.dedup();
        self.observed_owned_ollama_models = list;
    }

    fn set_unresolved_ollama_origins(&mut self, origins: &std::collections::HashSet<String>) {
        let prev_set: std::collections::HashSet<String> = self
            .observed_unresolved_ollama_origins
            .iter()
            .cloned()
            .collect();
        // C12-M04: Bump per-origin incarnation generation on EVERY transition between present and
        // absent so remove-then-readd across skipped IPC revisions is always distinguishable!
        for removed in prev_set.difference(origins) {
            let e = self
                .observed_ollama_origin_generations
                .entry(removed.clone())
                .or_insert(0);
            *e = e.saturating_add(1).max(1);
        }
        for added in origins.difference(&prev_set) {
            let e = self
                .observed_ollama_origin_generations
                .entry(added.clone())
                .or_insert(0);
            *e = e.saturating_add(1).max(1);
        }
        let mut list: Vec<String> = origins.iter().cloned().collect();
        list.sort_unstable();
        list.dedup();
        self.observed_unresolved_ollama_origins = list;
    }

    fn bump_ollama_origin_generation(&mut self, origin: &str) {
        let e = self
            .observed_ollama_origin_generations
            .entry(origin.to_string())
            .or_insert(0);
        *e = e.saturating_add(1).max(1);
    }

    fn persist_current_state(&mut self) -> Result<()> {
        let lane = self.observed_lane;
        let managed_pid = self.observed_managed_pid;
        let pending_pid = self.observed_startup_pending_owner_pid;
        let pending_bin = self.observed_startup_pending_bin_name.clone();
        self.write_state_with_pending(lane, managed_pid, pending_pid, pending_bin)
    }

    fn write_state(&mut self, lane: ActiveGpuLane, managed_pid: Option<u32>) -> Result<()> {
        self.write_state_with_pending(lane, managed_pid, None, None)
    }

    /// F-M01: Writes updated lane/PID while PRESERVING any foreign `startup_pending_owner_pid`
    /// and `startup_pending_bin_name` independently of VRAM threshold until managed startup
    /// explicitly reconciles them!
    fn write_state_preserving_foreign_pending(
        &mut self,
        lane: ActiveGpuLane,
        managed_pid: Option<u32>,
    ) -> Result<()> {
        let foreign_pending = self
            .observed_startup_pending_owner_pid
            .filter(|pid| *pid != std::process::id());
        let foreign_bin = if foreign_pending.is_some() {
            self.observed_startup_pending_bin_name.clone()
        } else {
            None
        };
        self.write_state_with_pending(lane, managed_pid, foreign_pending, foreign_bin)
    }

    fn write_state_with_pending(
        &mut self,
        lane: ActiveGpuLane,
        managed_pid: Option<u32>,
        startup_pending_owner_pid: Option<u32>,
        startup_pending_bin_name: Option<String>,
    ) -> Result<()> {
        use std::io::Write;
        let next_revision = self.observed_state_revision.saturating_add(1).max(1);
        let next_nonce = uuid::Uuid::new_v4().simple().to_string();
        let chain_id = self
            .observed_state_chain_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
        let persisted_mag_ts = if lane == ActiveGpuLane::Magnitude {
            self.observed_last_magnitude_used_unix_secs.filter(|&ts| ts > 0)
        } else {
            None
        };
        let persisted_mag_origin = if lane == ActiveGpuLane::Magnitude {
            self.observed_last_magnitude_origin.clone()
        } else {
            None
        };
        let persisted_mag_model = if lane == ActiveGpuLane::Magnitude {
            self.observed_last_magnitude_model.clone()
        } else {
            None
        };
        let rec = GpuIpcStateRecord {
            version: 2,
            lane: lane.as_tag().to_string(),
            managed_pid,
            startup_pending_owner_pid,
            startup_pending_bin_name: startup_pending_bin_name.clone(),
            unresolved_ollama_origins: self.observed_unresolved_ollama_origins.clone(),
            state_revision: next_revision,
            ollama_origin_generations: self.observed_ollama_origin_generations.clone(),
            owned_ollama_models: self.observed_owned_ollama_models.clone(),
            state_nonce: Some(next_nonce.clone()),
            state_chain_id: Some(chain_id.clone()),
            last_magnitude_used_unix_secs: persisted_mag_ts,
            last_magnitude_origin: persisted_mag_origin.clone(),
            last_magnitude_model: persisted_mag_model.clone(),
            unresolved_magnitude_origins: self.observed_unresolved_magnitude_origins.clone(),
        };
        let payload = serde_json::to_vec(&rec)?;
        let tmp_name = format!(
            "{}.tmp.{}.{}",
            self.state_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("gpu_residency.state.json"),
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        );
        let tmp_path = self.state_path.with_file_name(tmp_name);
        {
            let mut tmp = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)
                .with_context(|| format!("Falha ao criar estado IPC temporário {}", tmp_path.display()))?;
            if let Err(e) = tmp.write_all(&payload).and_then(|_| tmp.sync_all()) {
                drop(tmp);
                let _ = std::fs::remove_file(&tmp_path);
                return Err(anyhow!("Falha ao gravar estado IPC de GPU: {e}"));
            }
        }
        if let Err(e) = std::fs::rename(&tmp_path, &self.state_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(anyhow!(
                "Falha ao substituir atomicamente estado IPC em {}: {e}",
                self.state_path.display()
            ));
        }
        self.observed_lane = lane;
        self.observed_managed_pid = managed_pid;
        self.observed_startup_pending_owner_pid = startup_pending_owner_pid;
        self.observed_startup_pending_bin_name = startup_pending_bin_name;
        self.observed_state_revision = next_revision;
        self.observed_state_nonce = Some(next_nonce);
        self.observed_state_chain_id = Some(chain_id);
        self.observed_last_magnitude_used_unix_secs = persisted_mag_ts;
        self.observed_last_magnitude_origin = persisted_mag_origin;
        self.observed_last_magnitude_model = persisted_mag_model;
        self.observed_has_state_file = true;
        Ok(())
    }

    async fn acquire(path: Option<std::path::PathBuf>, exclusive: bool) -> Result<Option<Self>> {
        let Some(p) = path else {
            return Ok(None);
        };
        tokio::task::spawn_blocking(move || -> Result<Self> {
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let state_path = Self::state_path_for(&p);
            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&p)
                .with_context(|| format!("Falha ao abrir lock IPC de GPU em {}", p.display()))?;
            if exclusive {
                file.lock()
                    .with_context(|| format!("Falha ao adquirir lock exclusivo de GPU em {}", p.display()))?;
            } else {
                file.lock_shared()
                    .with_context(|| format!("Falha ao adquirir lock compartilhado de GPU em {}", p.display()))?;
            }
            let (
                observed_lane,
                observed_managed_pid,
                observed_startup_pending_owner_pid,
                observed_startup_pending_bin_name,
                observed_unresolved_ollama_origins,
                observed_state_revision,
                observed_state_nonce,
                observed_state_chain_id,
                observed_ollama_origin_generations,
                observed_owned_ollama_models,
                observed_last_magnitude_used_unix_secs,
                observed_last_magnitude_origin,
                observed_last_magnitude_model,
                observed_unresolved_magnitude_origins,
                observed_has_state_file,
            ) = Self::read_state_strict(&state_path, &mut file)?;
            Ok(Self {
                file,
                state_path,
                observed_lane,
                observed_managed_pid,
                observed_startup_pending_owner_pid,
                observed_startup_pending_bin_name,
                observed_unresolved_ollama_origins,
                observed_state_revision,
                observed_state_nonce,
                observed_state_chain_id,
                observed_ollama_origin_generations,
                observed_owned_ollama_models,
                observed_last_magnitude_used_unix_secs,
                observed_last_magnitude_origin,
                observed_last_magnitude_model,
                observed_unresolved_magnitude_origins,
                observed_has_state_file,
            })
        })
        .await
        .context("Task de lock IPC de GPU falhou")?
        .map(Some)
    }

    /// Codex R26 P2 #4 + R29 P2 #5: Bounded non-blocking polling variant of `acquire` using
    /// `try_lock`, checking `deadline` BOTH before and after lock acquisition AND bounding the
    /// `spawn_blocking` join itself with `tokio::time::timeout` so blocking-pool saturation NEVER
    /// causes `try_acquire_bounded` to exceed `max_wait`!
    async fn try_acquire_bounded(
        path: Option<std::path::PathBuf>,
        exclusive: bool,
        max_wait: Duration,
    ) -> Result<Option<Self>> {
        let Some(p) = path else {
            return Ok(None);
        };
        if max_wait.is_zero() {
            return Ok(None);
        }
        let deadline = Instant::now() + max_wait;
        let handle = tokio::task::spawn_blocking(move || -> Result<Option<Self>> {
            if Instant::now() >= deadline {
                return Ok(None);
            }
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let state_path = Self::state_path_for(&p);
            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&p)
                .with_context(|| format!("Falha ao abrir lock IPC de GPU em {}", p.display()))?;
            loop {
                if Instant::now() >= deadline {
                    return Ok(None);
                }
                let res = if exclusive {
                    file.try_lock()
                } else {
                    file.try_lock_shared()
                };
                match res {
                    Ok(()) => {
                        if Instant::now() >= deadline {
                            let _ = file.unlock();
                            return Ok(None);
                        }
                        break;
                    }
                    Err(std::fs::TryLockError::WouldBlock) => {
                        if Instant::now() >= deadline {
                            return Ok(None);
                        }
                        let rem = deadline.saturating_duration_since(Instant::now());
                        std::thread::sleep(Duration::from_millis(15).min(rem));
                    }
                    Err(std::fs::TryLockError::Error(e)) => {
                        return Err(e).with_context(|| {
                            format!("Falha ao adquirir lock IPC de GPU em {}", p.display())
                        });
                    }
                }
            }
            let (
                observed_lane,
                observed_managed_pid,
                observed_startup_pending_owner_pid,
                observed_startup_pending_bin_name,
                observed_unresolved_ollama_origins,
                observed_state_revision,
                observed_state_nonce,
                observed_state_chain_id,
                observed_ollama_origin_generations,
                observed_owned_ollama_models,
                observed_last_magnitude_used_unix_secs,
                observed_last_magnitude_origin,
                observed_last_magnitude_model,
                observed_unresolved_magnitude_origins,
                observed_has_state_file,
            ) = Self::read_state_strict(&state_path, &mut file)?;
            if Instant::now() >= deadline {
                let _ = file.unlock();
                return Ok(None);
            }
            Ok(Some(Self {
                file,
                state_path,
                observed_lane,
                observed_managed_pid,
                observed_startup_pending_owner_pid,
                observed_startup_pending_bin_name,
                observed_unresolved_ollama_origins,
                observed_state_revision,
                observed_state_nonce,
                observed_state_chain_id,
                observed_ollama_origin_generations,
                observed_owned_ollama_models,
                observed_last_magnitude_used_unix_secs,
                observed_last_magnitude_origin,
                observed_last_magnitude_model,
                observed_unresolved_magnitude_origins,
                observed_has_state_file,
            }))
        });
        let rem = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(rem, handle).await {
            Ok(Ok(res)) => res,
            Ok(Err(join_err)) => Err(anyhow!("Task de lock IPC bounded de GPU falhou: {join_err}")),
            Err(_) => Ok(None),
        }
    }
}

impl Drop for CrossProcessGpuLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// C2-H03: RAII GPU residency lease held by Arena and external callers so every local GPU warmup
/// and inference turn participates in the single shared coordinator (in-process + cross-process).
pub struct ExternalGpuGuard<'a> {
    _guard: tokio::sync::RwLockReadGuard<'a, ResidencyState>,
    _ipc: Option<CrossProcessGpuLock>,
    pub preload_state: PreloadCheckState,
    pub ownership_epoch: u64,
}

#[derive(Clone)]
pub struct LocalEngineManager {
    client: Client,
    /// Dedicated strictly-local HTTP transport: zero redirects (`Policy::none()`) & zero proxy env vars (`.no_proxy()`).
    loopback_client: Client,
    inner: Arc<RwLock<InnerState>>,
    start_lock: Arc<Mutex<()>>,
    /// H-04 + C2-H03: Unified GPU residency coordinator shared by workers, compression, shadow review,
    /// managed llama-server lifecycle, Arena, and AutoResearch.
    residency_lock: Arc<RwLock<ResidencyState>>,
    in_flight: Arc<AtomicUsize>,
    /// Tracks ONLY active local Magnitude inference turns (incremented after endpoint classification
    /// and residency-guard acquisition) so unrelated remote/Ollama requests never spoof Magnitude warmth!
    magnitude_in_flight: Arc<AtomicUsize>,
    /// H-05 + H4: Operator-configured minimum free host RAM floor (`routing.min_free_ram_mb`), preserved
    /// across managed cold starts, direct inference, standalone MCP reloads, and Arena warmups!
    configured_min_free_ram_mb: Arc<AtomicU64>,
    /// H4: Monotonic policy update epoch incremented on every authoritative `set_min_free_ram_mb` so
    /// an in-flight queued startup NEVER overwrites or overrides a newer operator RAM reserve!
    min_free_ram_policy_epoch: Arc<AtomicU64>,
    /// H-07: Optional injected hardware VRAM total (MiB) and Ollama base URL for isolated deterministic tests.
    vram_override_mb: Option<u64>,
    ram_available_override_mb: Option<u64>,
    ollama_base_override: Option<String>,
    /// C2-H03: Cross-process advisory lock path (`~/.equinox/gpu_residency.lock` in prod; injected in tests).
    ipc_lock_path: Option<std::path::PathBuf>,
    /// F-M01: Optional deterministic test hook simulating whether an orphan `llama-server` process is alive.
    orphan_llama_override: Option<bool>,
    /// F-H01: Counts actual outbound HTTP probe/chat dispatches so loopback-only regressions prove
    /// ZERO outbound requests are attempted against remote HTTPS endpoints!
    outbound_requests: Arc<AtomicUsize>,
    /// F-M06: Counts `ollama serve` spawn attempts in tests (plus optional test hook to exercise
    /// default-port spawn gating against an ephemeral loopback mock without touching :11434).
    #[cfg(test)]
    ollama_spawn_attempts: Arc<AtomicUsize>,
    #[cfg(test)]
    test_force_default_ollama_spawn_eligible: bool,
    /// Counts `magnitude serve` spawn attempts in tests (mirrors F-M06 for Magnitude auto-start).
    #[cfg(test)]
    magnitude_spawn_attempts: Arc<AtomicUsize>,
    #[cfg(test)]
    test_force_default_magnitude_spawn_eligible: bool,
    /// C10-M03: Optional test hook injecting an anonymous candidate for a specified endpoint to
    /// exercise production default-candidate anonymous fallback rejection in tests hermetically!
    #[cfg(test)]
    test_extra_anon_candidates: Vec<(String, String)>,
    /// Codex R29 P1 #1: Optional test hook simulating `magnitude models stop` failure/success.
    #[cfg(test)]
    test_magnitude_stop_override: Option<bool>,
}

struct InFlightGuard(Arc<AtomicUsize>);
impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// M-02 + C2-M02: Streaming bounded HTTP body reader that rejects excessive declared `Content-Length`
/// immediately, aborts on cumulative cap overflow, AND explicitly returns `Err` on transfer/chunk
/// stream errors (NEVER treating a broken transfer as clean EOF!).
pub async fn read_response_bytes_bounded(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(anyhow!(
                "Resposta HTTP excedeu o limite seguro ({len} > {max_bytes} bytes)."
            ));
        }
    }
    let mut out = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if out.len().saturating_add(chunk.len()) > max_bytes {
                    return Err(anyhow!(
                        "Resposta HTTP excedeu o limite seguro durante o streaming (>{max_bytes} bytes)."
                    ));
                }
                out.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(out),
            Err(e) => {
                return Err(anyhow!(
                    "Transferência HTTP interrompida antes do EOF: {e}"
                ));
            }
        }
    }
}

/// Derives `scheme://host:port` base origin from an OpenAI-compatible Ollama endpoint (e.g. `http://127.0.0.1:11434/v1` -> `http://127.0.0.1:11434`).
pub fn endpoint_origin_base(endpoint: &str) -> Option<String> {
    let url = LocalEngineConfig::parse_http_endpoint_url(endpoint).ok()?;
    let host = url.host_str()?;
    let mut base = format!("{}://{}", url.scheme(), host);
    if let Some(port) = url.port() {
        base.push(':');
        base.push_str(&port.to_string());
    }
    Some(base)
}

impl LocalEngineManager {
    pub fn new(cfg: &LocalEngineConfig) -> Self {
        let ipc_lock = if cfg!(test) {
            None
        } else {
            Some(crate::config::EquinoxConfig::home_dir().join("gpu_residency.lock"))
        };
        let min_ram = if cfg!(test) {
            3072
        } else {
            crate::config::EquinoxConfig::load_or_init()
                .map(|c| c.routing.min_free_ram_mb)
                .unwrap_or(3072)
        };
        Self::new_with_overrides(cfg, None, None, ipc_lock, min_ram)
    }

    /// H-05 + H4: Updates the live operator-configured RAM floor (`routing.min_free_ram_mb`) on the
    /// manager and advances the policy epoch so queued startups re-evaluate against the latest reserve!
    pub fn set_min_free_ram_mb(&self, mb: u64) {
        self.configured_min_free_ram_mb.store(mb, Ordering::SeqCst);
        self.min_free_ram_policy_epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// H4: Synchronizes live RAM-admission policy from an authoritative reloaded `EquinoxConfig`
    /// (used by standalone MCP reloads and live config writers).
    pub fn sync_policy_from_config(&self, full_cfg: &crate::config::EquinoxConfig) {
        self.set_min_free_ram_mb(full_cfg.routing.min_free_ram_mb);
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(
        cfg: &LocalEngineConfig,
        vram_override_mb: Option<u64>,
        ollama_base_override: Option<String>,
    ) -> Self {
        Self::new_with_overrides(cfg, vram_override_mb, ollama_base_override, None, 3072)
    }

    #[cfg(test)]
    pub(crate) fn with_ipc_lock_path(mut self, path: std::path::PathBuf) -> Self {
        self.ipc_lock_path = Some(path);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_ram_available_override_mb(mut self, mb: u64) -> Self {
        self.ram_available_override_mb = Some(mb);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_orphan_llama_override(mut self, alive: bool) -> Self {
        self.orphan_llama_override = Some(alive);
        self
    }

    #[cfg(test)]
    pub(crate) fn outbound_request_count(&self) -> usize {
        self.outbound_requests.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn with_test_default_ollama_spawn_eligible(mut self, enabled: bool) -> Self {
        self.test_force_default_ollama_spawn_eligible = enabled;
        self
    }

    #[cfg(test)]
    pub(crate) fn ollama_spawn_attempt_count(&self) -> usize {
        self.ollama_spawn_attempts.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn with_test_default_magnitude_spawn_eligible(mut self, enabled: bool) -> Self {
        self.test_force_default_magnitude_spawn_eligible = enabled;
        self
    }

    #[cfg(test)]
    pub(crate) fn magnitude_spawn_attempt_count(&self) -> usize {
        self.magnitude_spawn_attempts.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn with_test_extra_anon_candidate(
        mut self,
        name: impl Into<String>,
        endpoint: impl Into<String>,
    ) -> Self {
        self.test_extra_anon_candidates.push((name.into(), endpoint.into()));
        self
    }

    #[cfg(test)]
    pub(crate) fn with_test_magnitude_stop_override(mut self, ok: bool) -> Self {
        self.test_magnitude_stop_override = Some(ok);
        self
    }

    fn new_with_overrides(
        cfg: &LocalEngineConfig,
        vram_override_mb: Option<u64>,
        ollama_base_override: Option<String>,
        ipc_lock_path: Option<std::path::PathBuf>,
        min_free_ram_mb: u64,
    ) -> Self {
        // H-07: Disable HTTP redirects on BOTH remote and loopback clients so a consented HTTPS
        // destination can NEVER redirect inference prompts or source code to an unconsented host!
        // R5-MAG + Cold-Load Fix: Allow up to 390s on HTTP transport so Magnitude's 20-37 GB MoE
        // cold weight import (~220s) + first SSD-streaming prefill (~69s) never hit reqwest's timeout
        // prematurely before the worker's 360s cold Step-1 budget. Callers enforce tighter `tokio::time::timeout`.
        let client = Client::builder()
            .timeout(Duration::from_secs(390))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest client");
        let loopback_client = Client::builder()
            .timeout(Duration::from_secs(390))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .expect("reqwest loopback client");
        Self {
            client,
            loopback_client,
            inner: Arc::new(RwLock::new(InnerState {
                managed: None,
                last_used: None,
                status: "idle_unloaded".to_string(),
                active_endpoint: cfg.endpoint.clone(),
                active_model: cfg.model.clone(),
                last_error: None,
            })),
            start_lock: Arc::new(Mutex::new(())),
            residency_lock: Arc::new(RwLock::new(ResidencyState {
                active_lane: ActiveGpuLane::None,
                owned_ollama_models: std::collections::HashSet::new(),
                externally_owned_ollama_models: std::collections::HashSet::new(),
                last_known_ollama_origin: if LocalEngineConfig::is_ollama_endpoint(&cfg.endpoint) {
                    LocalEngineConfig::ollama_native_api_base_from_endpoint(&cfg.endpoint)
                } else {
                    None
                },
                unresolved_ollama_origins: std::collections::HashSet::new(),
                last_reconciled_at: None,
                last_magnitude_model: None,
                last_magnitude_pending_model: None,
                last_magnitude_origin: None,
                unresolved_magnitude_origins: std::collections::BTreeSet::new(),
                retained_magnitude_origin_unpersisted: false,
                magnitude_confirmed_resident: false,
                last_magnitude_confirmed_at: None,
                last_magnitude_instance_id: None,
                ownership_epoch: 1,
                last_synced_ipc_revision: 0,
                max_observed_ipc_revision_by_chain: std::collections::BTreeMap::new(),
                last_synced_ipc_nonce: None,
                last_synced_ipc_chain_id: None,
                ipc_state_lost: false,
                has_synced_ipc: false,
                retained_origins_unpersisted: false,
                synced_origin_generations: std::collections::BTreeMap::new(),
                last_observed_managed_pid: None,
                last_observed_startup_pending_owner_pid: None,
                last_observed_startup_pending_bin_name: None,
                retained_managed_owner_unpersisted: false,
            })),
            in_flight: Arc::new(AtomicUsize::new(0)),
            magnitude_in_flight: Arc::new(AtomicUsize::new(0)),
            configured_min_free_ram_mb: Arc::new(AtomicU64::new(min_free_ram_mb)),
            min_free_ram_policy_epoch: Arc::new(AtomicU64::new(0)),
            vram_override_mb,
            ram_available_override_mb: None,
            ollama_base_override,
            ipc_lock_path,
            orphan_llama_override: None,
            outbound_requests: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            ollama_spawn_attempts: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            test_force_default_ollama_spawn_eligible: false,
            #[cfg(test)]
            magnitude_spawn_attempts: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            test_force_default_magnitude_spawn_eligible: false,
            #[cfg(test)]
            test_extra_anon_candidates: Vec::new(),
            #[cfg(test)]
            test_magnitude_stop_override: None,
        }
    }

    /// Lock-order-safe check using an already-acquired `ResidencyState` read guard.
    /// R11: Requires an explicit confirmed-resident turn AND checks its dedicated confirmation
    /// timestamp (never revived by backend discovery updating `inner.last_used`!).
    async fn is_magnitude_model_resident_with_guard(
        &self,
        r: &ResidencyState,
        want_model: &str,
    ) -> bool {
        let same_model = r
            .last_magnitude_model
            .as_deref()
            .map(|m| m.eq_ignore_ascii_case(want_model.trim()))
            .unwrap_or(false);
        if r.active_lane != ActiveGpuLane::Magnitude
            || !r.magnitude_confirmed_resident
            || !same_model
        {
            return false;
        }
        r.last_magnitude_confirmed_at
            .map(|t| t.elapsed() < Duration::from_secs(Self::MAGNITUDE_WARM_WINDOW_SECS))
            .unwrap_or(false)
    }

    /// Returns true ONLY when THIS process has confirmed a live Magnitude turn for `want_model`
    /// within `within_secs` AND the cross-process IPC state file still shows continuous un-evicted
    /// Magnitude residency (same revision, nonce, chain_id, and active warm timestamp).
    /// Conservatively returns `false` across restarts, model switches, sibling evictions, or if
    /// `residency_lock` cannot be acquired within 2s (Codex R27 P2 #5) so cold-load SLA is never undercut!
    pub async fn is_magnitude_confirmed_warm_locally(
        &self,
        want_model: &str,
        within_secs: u64,
    ) -> bool {
        let Ok(r) = tokio::time::timeout(Duration::from_secs(2), self.residency_lock.read()).await
        else {
            return false;
        };
        let same_model = r
            .last_magnitude_model
            .as_deref()
            .map(|m| m.eq_ignore_ascii_case(want_model.trim()))
            .unwrap_or(false);
        if r.active_lane != ActiveGpuLane::Magnitude
            || !r.magnitude_confirmed_resident
            || !same_model
        {
            return false;
        }
        let local_fresh = r
            .last_magnitude_confirmed_at
            .map(|t| t.elapsed() < Duration::from_secs(within_secs))
            .unwrap_or(false);
        if !local_fresh {
            return false;
        }
        if let Some(ref lock_path) = self.ipc_lock_path {
            let state_path = CrossProcessGpuLock::state_path_for(lock_path);
            let Ok(raw) = std::fs::read_to_string(&state_path) else {
                return false;
            };
            let Ok(rec) = serde_json::from_str::<GpuIpcStateRecord>(&raw) else {
                return false;
            };
            let ipc_warm_fresh = rec
                .last_magnitude_used_unix_secs
                .filter(|&ts| ts > 0)
                .map(|ts| {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    now >= ts && now.saturating_sub(ts) < within_secs
                })
                .unwrap_or(false);
            if rec.version != 2
                || !rec.lane.eq_ignore_ascii_case("magnitude")
                || rec.state_revision != r.last_synced_ipc_revision
                || rec.state_nonce.is_none()
                || rec.state_nonce != r.last_synced_ipc_nonce
                || rec.state_chain_id.is_none()
                || rec.state_chain_id != r.last_synced_ipc_chain_id
                || !ipc_warm_fresh
            {
                return false;
            }
        }
        true
    }

    fn magnitude_origin_from_endpoint(endpoint: &str) -> Option<String> {
        let u = LocalEngineConfig::parse_http_endpoint_url(endpoint).ok()?;
        let host = u.host_str()?;
        Some(match u.port() {
            Some(p) => format!("{}://{host}:{p}", u.scheme()),
            None => format!("{}://{host}", u.scheme()),
        })
    }

    /// Codex R27 P1 #2 + R28 P1 #2/#3 + R30 P1 #1/#2:
    /// Phase 1 (BEFORE stop): Clears local warm confirmation + IPC warm timestamp/model while
    /// RETAINING `ActiveGpuLane::Magnitude` + `last_magnitude_origin` in IPC so if eviction FAILS,
    /// warm confirmation is already cleared AND the next manager STILL sees Magnitude as needing
    /// eviction (NEVER falsely publishing `ActiveGpuLane::None` before stop succeeds!).
    /// Codex R33 P1 #1/#2/#3: Single shared predicate deciding whether Magnitude had prior GPU
    /// residency (across local lane, authoritative IPC lane, confirmation, or retained custom origin).
    fn was_magnitude_previously_active(
        w: &ResidencyState,
        ipc_lane_before: ActiveGpuLane,
        ipc_opt: Option<&CrossProcessGpuLock>,
    ) -> bool {
        w.active_lane == ActiveGpuLane::Magnitude
            || ipc_lane_before == ActiveGpuLane::Magnitude
            || w.magnitude_confirmed_resident
            || w.last_magnitude_origin.is_some()
            || !w.unresolved_magnitude_origins.is_empty()
            || ipc_opt.is_some_and(|lk| !lk.observed_unresolved_magnitude_origins.is_empty())
    }

    /// Codex R33 P1 #2 + R34 P1 #1 + R35 P1 #1/#2: Immediately re-anchors BOTH retained Magnitude
    /// origins (preserving the UNION of local + IPC-observed Magnitude origins!) AND retained
    /// unresolved Ollama origins whenever the IPC state file disappeared, reset, or rolled back,
    /// BEFORE any eviction or lane admission can fail midway or proceed without probing every origin!
    fn reanchor_retained_magnitude_origin_if_ipc_lost(
        w: &mut ResidencyState,
        ipc_opt: Option<&mut CrossProcessGpuLock>,
    ) -> Result<()> {
        if let Some(lk) = ipc_opt {
            let needs_mag_reanchor = (!lk.observed_has_state_file
                || w.retained_magnitude_origin_unpersisted)
                && (!w.unresolved_magnitude_origins.is_empty()
                    || w.last_magnitude_origin.is_some()
                    || w.active_lane == ActiveGpuLane::Magnitude);
            let needs_ollama_reanchor = w.retained_origins_unpersisted
                && (!w.unresolved_ollama_origins.is_empty()
                    || w.last_known_ollama_origin.is_some());
            let needs_managed_reanchor = w.retained_managed_owner_unpersisted
                && (w.last_observed_managed_pid.is_some()
                    || w.last_observed_startup_pending_owner_pid.is_some());
            if needs_mag_reanchor || needs_ollama_reanchor || needs_managed_reanchor {
                let prev_hwm = w
                    .max_observed_ipc_revision_by_chain
                    .get(&lk.observed_state_chain_id)
                    .copied()
                    .unwrap_or(0)
                    .max(w.last_synced_ipc_revision);
                lk.observed_state_revision = lk.observed_state_revision.max(prev_hwm);
                if let Some(ref last_o) = w.last_known_ollama_origin {
                    w.unresolved_ollama_origins.insert(last_o.clone());
                }
                lk.set_unresolved_ollama_origins(&w.unresolved_ollama_origins);
                lk.set_owned_ollama_models(&w.owned_ollama_models);
                let effective_managed_pid = if w.retained_managed_owner_unpersisted {
                    w.last_observed_managed_pid
                        .filter(|pid| is_os_pid_alive(*pid))
                        .or_else(|| lk.observed_managed_pid.filter(|pid| is_os_pid_alive(*pid)))
                } else {
                    lk.observed_managed_pid
                        .filter(|pid| is_os_pid_alive(*pid))
                        .or_else(|| w.last_observed_managed_pid.filter(|pid| is_os_pid_alive(*pid)))
                };
                let (effective_pending_pid, effective_pending_bin) =
                    if w.retained_managed_owner_unpersisted
                        && w.last_observed_startup_pending_owner_pid.is_some()
                    {
                        (
                            w.last_observed_startup_pending_owner_pid,
                            w.last_observed_startup_pending_bin_name.clone(),
                        )
                    } else if lk.observed_startup_pending_owner_pid.is_some() {
                        (
                            lk.observed_startup_pending_owner_pid,
                            lk.observed_startup_pending_bin_name.clone(),
                        )
                    } else {
                        (
                            w.last_observed_startup_pending_owner_pid,
                            w.last_observed_startup_pending_bin_name.clone(),
                        )
                    };
                if needs_mag_reanchor {
                    if let Some(ref local_orig) = w.last_magnitude_origin {
                        w.unresolved_magnitude_origins.insert(local_orig.clone());
                    }
                    if lk.observed_lane == ActiveGpuLane::Magnitude {
                        if let Some(ref obs_orig) = lk.observed_last_magnitude_origin {
                            w.unresolved_magnitude_origins.insert(obs_orig.clone());
                        }
                    }
                    for o in &lk.observed_unresolved_magnitude_origins {
                        w.unresolved_magnitude_origins.insert(o.clone());
                    }
                    if w.unresolved_magnitude_origins.is_empty() {
                        w.unresolved_magnitude_origins
                            .insert("http://127.0.0.1:10100".to_string());
                    }
                    let primary_orig = w
                        .last_magnitude_origin
                        .clone()
                        .or_else(|| w.unresolved_magnitude_origins.iter().next().cloned())
                        .unwrap_or_else(|| "http://127.0.0.1:10100".to_string());
                    w.last_magnitude_origin = Some(primary_orig.clone());
                    w.active_lane = ActiveGpuLane::Magnitude;
                    lk.set_unresolved_magnitude_origins(&w.unresolved_magnitude_origins);
                    lk.set_last_magnitude_origin(Some(primary_orig));
                    lk.set_last_magnitude_model(None);
                    lk.set_last_magnitude_used_unix_secs(None);
                    lk.write_state_with_pending(
                        ActiveGpuLane::Magnitude,
                        effective_managed_pid,
                        effective_pending_pid,
                        effective_pending_bin,
                    )
                    .context(
                        "Falha ao re-ancorar origem(ns) Magnitude retida(s) após perda/rollback do arquivo IPC",
                    )?;
                    w.retained_magnitude_origin_unpersisted = false;
                    commit_ipc_sync(w, lk);
                } else {
                    let target_lane = if effective_managed_pid.is_some()
                        && lk.observed_lane == ActiveGpuLane::None
                    {
                        ActiveGpuLane::ManagedLlama
                    } else {
                        lk.observed_lane
                    };
                    lk.set_unresolved_magnitude_origins(&w.unresolved_magnitude_origins);
                    lk.write_state_with_pending(
                        target_lane,
                        effective_managed_pid,
                        effective_pending_pid,
                        effective_pending_bin,
                    )
                    .context(
                        "Falha ao re-ancorar estado retido (Ollama/llama-server) após perda/rollback do arquivo IPC",
                    )?;
                    commit_ipc_sync(w, lk);
                }
            }
        }
        Ok(())
    }

    /// Codex R32 P1 #1/#2 + R35 P1 #1: Collects EVERY distinct Magnitude origin that may currently
    /// hold VRAM (union of local `unresolved_magnitude_origins`, IPC `observed_unresolved_magnitude_origins`,
    /// IPC `observed_last_magnitude_origin`, local `last_magnitude_origin`, or legacy `:10100`
    /// fallback when Magnitude was active without an explicit origin), optionally excluding the
    /// target Magnitude origin when staying on Magnitude.
    fn resolve_all_previous_magnitude_origins(
        w: &ResidencyState,
        ipc_opt: Option<&CrossProcessGpuLock>,
        exclude_origin: Option<&str>,
    ) -> Vec<String> {
        let mut set: std::collections::BTreeSet<String> = w.unresolved_magnitude_origins.clone();
        if let Some(lk) = ipc_opt {
            for o in &lk.observed_unresolved_magnitude_origins {
                set.insert(o.clone());
            }
            if let Some(ref o) = lk.observed_last_magnitude_origin {
                set.insert(o.clone());
            }
        }
        if let Some(ref o) = w.last_magnitude_origin {
            set.insert(o.clone());
        }
        if set.is_empty() {
            let was_mag = w.active_lane == ActiveGpuLane::Magnitude
                || ipc_opt.is_some_and(|lk| lk.observed_lane == ActiveGpuLane::Magnitude);
            if was_mag {
                set.insert("http://127.0.0.1:10100".to_string());
            }
        }
        if let Some(ex) = exclude_origin {
            set.remove(ex);
        }
        set.into_iter().collect()
    }

    /// Codex R35 P1 #1: Evicts EVERY unresolved/previous Magnitude origin cleanly in two phases,
    /// persisting progress after each confirmed stop so partial failure NEVER drops an un-evicted
    /// origin!
    async fn evict_all_magnitude_origins_verified(
        &self,
        cfg: &LocalEngineConfig,
        w: &mut ResidencyState,
        mut ipc_opt: Option<&mut CrossProcessGpuLock>,
        exclude_origin: Option<&str>,
    ) -> Result<()> {
        let origins_to_evict =
            Self::resolve_all_previous_magnitude_origins(w, ipc_opt.as_deref(), exclude_origin);
        if origins_to_evict.is_empty() {
            if exclude_origin.is_none() {
                Self::mark_magnitude_evicted_after_stop(w, ipc_opt)?;
            }
            return Ok(());
        }
        for o in &origins_to_evict {
            w.unresolved_magnitude_origins.insert(o.clone());
        }
        Self::clear_magnitude_residency_before_stop(w, ipc_opt.as_deref_mut())?;
        for orig in &origins_to_evict {
            self.stop_magnitude_active_model_verified(cfg, Some(orig.as_str()))
                .await?;
            w.unresolved_magnitude_origins.remove(orig);
            // Codex R44 P2 #6: NEVER stamp the new `exclude_origin` into memory or IPC BEFORE
            // admission (foreign llama guard + Ollama eviction) finishes! Keep only actually
            // remaining un-evicted origins here.
            if w.last_magnitude_origin.as_deref() == Some(orig.as_str()) {
                w.last_magnitude_origin = w.unresolved_magnitude_origins.iter().next().cloned();
            }
            if !w.unresolved_magnitude_origins.is_empty() {
                if let Some(ref mut lk) = ipc_opt {
                    lk.set_unresolved_magnitude_origins(&w.unresolved_magnitude_origins);
                    lk.set_last_magnitude_origin(w.last_magnitude_origin.clone());
                    lk.persist_current_state()
                        .context("Falha ao atualizar lista IPC de origens Magnitude restantes")?;
                    commit_ipc_sync(w, lk);
                }
            }
        }
        if w.unresolved_magnitude_origins.is_empty() {
            Self::mark_magnitude_evicted_after_stop(w, ipc_opt)?;
        } else if let Some(lk) = ipc_opt {
            lk.set_unresolved_magnitude_origins(&w.unresolved_magnitude_origins);
            lk.set_last_magnitude_origin(w.last_magnitude_origin.clone());
            lk.persist_current_state()
                .context("Falha ao limpar origens Magnitude anteriores após troca de origem")?;
            commit_ipc_sync(w, lk);
        }
        Ok(())
    }

    fn clear_magnitude_residency_before_stop(
        w: &mut ResidencyState,
        ipc_opt: Option<&mut CrossProcessGpuLock>,
    ) -> Result<()> {
        let all_origins = Self::resolve_all_previous_magnitude_origins(w, ipc_opt.as_deref(), None);
        for o in &all_origins {
            w.unresolved_magnitude_origins.insert(o.clone());
        }
        let primary_origin = all_origins.first().cloned();
        if w.active_lane == ActiveGpuLane::Magnitude
            || w.magnitude_confirmed_resident
            || w.last_magnitude_model.is_some()
            || w.last_magnitude_pending_model.is_some()
            || w.last_magnitude_confirmed_at.is_some()
            || w.last_magnitude_instance_id.is_some()
        {
            w.last_magnitude_model = None;
            w.last_magnitude_pending_model = None;
            w.magnitude_confirmed_resident = false;
            w.last_magnitude_confirmed_at = None;
            w.last_magnitude_instance_id = None;
            w.ownership_epoch = w.ownership_epoch.wrapping_add(1);
        }
        if let Some(lk) = ipc_opt {
            let had_warm = lk.observed_last_magnitude_used_unix_secs.is_some()
                || lk.observed_last_magnitude_model.is_some();
            let prev_unres = lk.observed_unresolved_magnitude_origins.clone();
            lk.set_last_magnitude_used_unix_secs(None);
            lk.set_last_magnitude_model(None);
            lk.set_unresolved_magnitude_origins(&w.unresolved_magnitude_origins);
            let unres_changed = lk.observed_unresolved_magnitude_origins != prev_unres;
            if lk.observed_lane != ActiveGpuLane::Magnitude {
                if let Some(ref orig) = primary_origin {
                    lk.set_last_magnitude_origin(Some(orig.clone()));
                    lk.write_state_preserving_foreign_pending(
                        ActiveGpuLane::Magnitude,
                        lk.observed_managed_pid,
                    )
                    .context(
                        "Falha ao re-ancorar origem Magnitude retida no IPC antes da evicção",
                    )?;
                    commit_ipc_sync(w, lk);
                }
            } else if had_warm || unres_changed {
                lk.persist_current_state()
                    .context("Falha ao limpar confirmação warm IPC do Magnitude antes de descarregar modelo")?;
                commit_ipc_sync(w, lk);
            }
        }
        Ok(())
    }

    /// Codex R30 P1 #1: Phase 2 (ONLY AFTER ALL `stop_magnitude_active_model_verified` calls return `Ok(())`!):
    /// Clears `last_magnitude_origin` + `unresolved_magnitude_origins` and transitions IPC lane to `None`.
    fn mark_magnitude_evicted_after_stop(
        w: &mut ResidencyState,
        ipc_opt: Option<&mut CrossProcessGpuLock>,
    ) -> Result<()> {
        w.last_magnitude_origin = None;
        w.last_magnitude_pending_model = None;
        w.unresolved_magnitude_origins.clear();
        w.retained_magnitude_origin_unpersisted = false;
        if w.active_lane == ActiveGpuLane::Magnitude {
            w.active_lane = ActiveGpuLane::None;
        }
        if let Some(lk) = ipc_opt {
            let had_unres = !lk.observed_unresolved_magnitude_origins.is_empty();
            lk.set_last_magnitude_origin(None);
            lk.set_last_magnitude_model(None);
            lk.set_last_magnitude_used_unix_secs(None);
            lk.set_unresolved_magnitude_origins(&w.unresolved_magnitude_origins);
            if lk.observed_lane == ActiveGpuLane::Magnitude {
                lk.write_state_preserving_foreign_pending(
                    ActiveGpuLane::None,
                    lk.observed_managed_pid,
                )
                .context("Falha ao registrar evicção IPC da faixa Magnitude")?;
                commit_ipc_sync(w, lk);
            } else if had_unres {
                lk.persist_current_state()
                    .context("Falha ao limpar origens Magnitude resolvidas no IPC")?;
                commit_ipc_sync(w, lk);
            }
        }
        Ok(())
    }

    /// Codex R25 P2 #7 + R26 P2 #4: Clears confirmed Magnitude warm residency (both in-memory and
    /// best-effort in the cross-process IPC record within a strict bounded deadline so startup and
    /// execution deadlines are NEVER delayed by an external process holding the IPC lock!).
    async fn invalidate_magnitude_residency_bounded(
        &self,
        expected_epoch: Option<u64>,
        max_wait: Duration,
    ) {
        let deadline = Instant::now() + max_wait;
        let Ok(mut w) = tokio::time::timeout(
            deadline.saturating_duration_since(Instant::now()),
            self.residency_lock.write(),
        )
        .await
        else {
            return;
        };
        if let Some(exp) = expected_epoch {
            if w.ownership_epoch != exp {
                return;
            }
        }
        let had_state = w.magnitude_confirmed_resident
            || w.last_magnitude_confirmed_at.is_some()
            || w.last_magnitude_instance_id.is_some()
            || w.last_magnitude_model.is_some()
            || w.last_magnitude_pending_model.is_some();
        if had_state {
            w.magnitude_confirmed_resident = false;
            w.last_magnitude_confirmed_at = None;
            w.last_magnitude_instance_id = None;
            w.last_magnitude_model = None;
            w.last_magnitude_pending_model = None;
            w.ownership_epoch = w.ownership_epoch.wrapping_add(1);
        }
        if w.active_lane == ActiveGpuLane::Magnitude {
            let rem = deadline.saturating_duration_since(Instant::now());
            if !rem.is_zero() {
                if let Ok(Some(mut ipc_excl)) =
                    CrossProcessGpuLock::try_acquire_bounded(self.ipc_lock_path.clone(), true, rem)
                        .await
                {
                    if ipc_excl.observed_lane == ActiveGpuLane::Magnitude
                        && ipc_excl.observed_state_revision == w.last_synced_ipc_revision
                        && ipc_excl.observed_state_nonce == w.last_synced_ipc_nonce
                        && ipc_excl.observed_state_chain_id == w.last_synced_ipc_chain_id
                        && ipc_excl.observed_last_magnitude_used_unix_secs.is_some()
                    {
                        ipc_excl.set_last_magnitude_used_unix_secs(None);
                        if ipc_excl.persist_current_state().is_ok() {
                            commit_ipc_sync(&mut w, &ipc_excl);
                        }
                    }
                }
            }
        }
    }

    /// Codex R45 P2 #8 + R46 P2 #6 + R47 P2 #6: Performs validation, invalidation, and provisional
    /// origin rollback under ONE single `residency_lock.write()` acquisition. Requires non-empty
    /// exact `expected_model_key`, exact `w.ownership_epoch == expected_epoch`, matching local
    /// origin/pending state, AND matching authoritative IPC `(rev, nonce, chain_id, origin)` before
    /// performing ANY mutation! Returns completely unchanged on ANY mismatch or IPC timeout!
    async fn rollback_provisional_magnitude_origin_bounded(
        &self,
        expected_epoch: u64,
        expected_ipc_rev: u64,
        expected_ipc_nonce: Option<String>,
        expected_ipc_chain_id: Option<String>,
        expected_model_key: &str,
        provisional_origin: Option<String>,
        max_wait: Duration,
    ) {
        let model_key = expected_model_key.trim();
        if model_key.is_empty() {
            return;
        }
        let Some(orig) = provisional_origin else {
            return;
        };
        let deadline = Instant::now() + max_wait;
        let Ok(mut w) = tokio::time::timeout(
            deadline.saturating_duration_since(Instant::now()),
            self.residency_lock.write(),
        )
        .await
        else {
            return;
        };
        let local_matches = w.ownership_epoch == expected_epoch
            && w.active_lane == ActiveGpuLane::Magnitude
            && !w.magnitude_confirmed_resident
            && w.last_magnitude_pending_model
                .as_deref()
                .is_some_and(|m| m.eq_ignore_ascii_case(model_key))
            && w.last_magnitude_origin.as_deref() == Some(orig.as_str())
            && !w.unresolved_magnitude_origins.contains(&orig)
            && w.unresolved_magnitude_origins.is_empty();
        if !local_matches {
            return;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return;
        }
        let ipc_opt = if self.ipc_lock_path.is_some() {
            match CrossProcessGpuLock::try_acquire_bounded(self.ipc_lock_path.clone(), true, rem)
                .await
            {
                Ok(Some(lk)) => Some(lk),
                // Codex R47 P2 #6: IPC is configured but could not be acquired -> return completely
                // unchanged without mutating local pending/confirmed state or advancing epoch!
                _ => return,
            }
        } else {
            None
        };

        if let Some(ref lk) = ipc_opt {
            let ipc_identity_matches = lk.observed_lane == ActiveGpuLane::Magnitude
                && lk.observed_state_revision == expected_ipc_rev
                && lk.observed_state_nonce == expected_ipc_nonce
                && lk.observed_state_chain_id == expected_ipc_chain_id
                && lk.observed_last_magnitude_origin.as_deref() == Some(orig.as_str())
                && lk.observed_unresolved_magnitude_origins.is_empty();
            if !ipc_identity_matches {
                return;
            }
        }

        if let Some(mut lk) = ipc_opt {
            lk.set_last_magnitude_origin(None);
            lk.set_last_magnitude_model(None);
            lk.set_last_magnitude_used_unix_secs(None);
            let preserved_pid = lk.observed_managed_pid;
            if lk
                .write_state_preserving_foreign_pending(ActiveGpuLane::None, preserved_pid)
                .is_ok()
            {
                w.magnitude_confirmed_resident = false;
                w.last_magnitude_confirmed_at = None;
                w.last_magnitude_instance_id = None;
                w.last_magnitude_model = None;
                w.last_magnitude_pending_model = None;
                w.last_magnitude_origin = None;
                w.active_lane = ActiveGpuLane::None;
                w.last_reconciled_at = None;
                w.ownership_epoch = w.ownership_epoch.wrapping_add(1);
                commit_ipc_sync(&mut w, &lk);
            }
        } else {
            w.magnitude_confirmed_resident = false;
            w.last_magnitude_confirmed_at = None;
            w.last_magnitude_instance_id = None;
            w.last_magnitude_model = None;
            w.last_magnitude_pending_model = None;
            w.last_magnitude_origin = None;
            w.active_lane = ActiveGpuLane::None;
            w.last_reconciled_at = None;
            w.ownership_epoch = w.ownership_epoch.wrapping_add(1);
        }
    }

    /// Codex R25 P2 #7 + R26 P2 #3/#4 + R27 P2 #5: Bounded end-to-end warm-residency check (5s cap
    /// across EVERY lock read, `/health` probe, post-probe revalidation, and invalidation — returns
    /// conservative `false` on timeout so callers NEVER block indefinitely behind a held IPC lock!):
    /// 1. Checks local + IPC residency + snapshots `(ownership_epoch, last_magnitude_instance_id)`.
    /// 2. Probes live Magnitude `/health` to verify the EXACT same Magnitude daemon boot instance (`id:pid`).
    /// 3. Revalidates `ownership_epoch` + authoritative IPC identity AFTER `/health` returns.
    pub async fn is_magnitude_confirmed_warm_for_endpoint(
        &self,
        endpoint: &str,
        want_model: &str,
        within_secs: u64,
    ) -> bool {
        let op_deadline = Instant::now() + Duration::from_secs(5);
        let rem = || op_deadline.saturating_duration_since(Instant::now());
        if !tokio::time::timeout(
            rem(),
            self.is_magnitude_confirmed_warm_locally(want_model, within_secs),
        )
        .await
        .unwrap_or(false)
        {
            return false;
        }
        let Ok(r) = tokio::time::timeout(rem(), self.residency_lock.read()).await else {
            return false;
        };
        let (epoch_before, expected_instance_id, active_mag_origin) = (
            r.ownership_epoch,
            r.last_magnitude_instance_id.clone(),
            r.last_magnitude_origin.clone(),
        );
        drop(r);
        let Some(origin) = Self::magnitude_origin_from_endpoint(endpoint) else {
            return false;
        };
        // Codex R44 P2 #7: Probing a DIFFERENT Magnitude endpoint/origin for the same model MUST
        // NOT probe-invalidate the healthy active origin's residency or shared IPC warm timestamp!
        if active_mag_origin.as_deref() != Some(origin.as_str()) {
            return false;
        }
        let probe_budget = rem().min(Duration::from_secs(4));
        if probe_budget.is_zero() {
            return false;
        }
        match tokio::time::timeout(probe_budget, self.probe_magnitude_health_instance(&origin)).await
        {
            Ok((MagnitudeHealthProbe::ConfirmedOffline, _)) => {
                let inv_budget = rem().min(Duration::from_secs(1));
                if !inv_budget.is_zero() {
                    self.invalidate_magnitude_residency_bounded(Some(epoch_before), inv_budget)
                        .await;
                }
                false
            }
            Ok((MagnitudeHealthProbe::Ready, live_id)) => {
                match (expected_instance_id.as_deref(), live_id.as_deref()) {
                    (Some(exp), Some(cur)) if exp == cur => {
                        let Ok(r) = tokio::time::timeout(rem(), self.residency_lock.read()).await
                        else {
                            return false;
                        };
                        let epoch_unchanged = r.ownership_epoch == epoch_before
                            && r.last_magnitude_instance_id.as_deref() == Some(exp);
                        drop(r);
                        epoch_unchanged
                            && tokio::time::timeout(
                                rem(),
                                self.is_magnitude_confirmed_warm_locally(want_model, within_secs),
                            )
                            .await
                            .unwrap_or(false)
                    }
                    (Some(_), _) => {
                        let inv_budget = rem().min(Duration::from_secs(1));
                        if !inv_budget.is_zero() {
                            self.invalidate_magnitude_residency_bounded(
                                Some(epoch_before),
                                inv_budget,
                            )
                            .await;
                        }
                        false
                    }
                    (None, _) => false,
                }
            }
            Ok((MagnitudeHealthProbe::Error, _)) | Err(_) => false,
        }
    }

    /// Returns true when Magnitude currently has an active local inference turn in flight OR
    /// holds the authoritative GPU lane within `within_secs` (consulting cross-process IPC state
    /// FIRST when `ipc_lock_path` is configured so a sibling switching to Ollama IMMEDIATELY clears
    /// stale warm state — even while this manager has an unrelated remote/Ollama request in flight!).
    pub async fn is_magnitude_warm(&self, within_secs: u64) -> bool {
        if self.magnitude_in_flight.load(Ordering::SeqCst) > 0 {
            return true;
        }
        if let Some(ref lock_path) = self.ipc_lock_path {
            let state_path = CrossProcessGpuLock::state_path_for(lock_path);
            if let Ok(raw) = std::fs::read_to_string(&state_path) {
                if let Ok(rec) = serde_json::from_str::<GpuIpcStateRecord>(&raw) {
                    if rec.version == 2 {
                        if !rec.lane.eq_ignore_ascii_case("magnitude") {
                            return false;
                        }
                        if let Some(ts) = rec.last_magnitude_used_unix_secs.filter(|&v| v > 0) {
                            let now = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or(0);
                            return now >= ts && now.saturating_sub(ts) < within_secs;
                        }
                        return false;
                    }
                }
            }
            return false;
        }
        // In-process-only fallback when no cross-process IPC lock is configured (e.g. unit tests).
        let lane = self.residency_lock.read().await.active_lane;
        if lane == ActiveGpuLane::Magnitude {
            let g = self.inner.read().await;
            if g.last_used
                .map(|t| t.elapsed() < Duration::from_secs(within_secs))
                .unwrap_or(false)
            {
                return true;
            }
        }
        false
    }

    /// Keep loaded Magnitude MoE weights warm for 6h so 5-second background Ollama helpers
    /// never evict a 20.5 GB model and trigger another ~215s cold load.
    pub const MAGNITUDE_WARM_WINDOW_SECS: u64 = 21_600;

    /// Returns true when a local Work Order is queued/running OR Magnitude holds a warm
    /// coder model in VRAM (6h window) so optional background Ollama helpers
    /// (Agora summaries, Ombro, Kaizen distiller, LLM Wiki, Auto-Mem) NEVER trigger WDDM
    /// VRAM eviction (`magnitude models stop`) on <=16 GB GPUs!
    pub async fn should_defer_background_ollama(&self) -> bool {
        !crate::worker::queue_is_empty()
            || self.is_magnitude_warm(Self::MAGNITUDE_WARM_WINDOW_SECS).await
    }

    /// Returns true ONLY when `endpoint` strictly targets a loopback host (`127.x.x.x`, `::1`, or `localhost`),
    /// with no userinfo, query string, or fragment (`H-01`).
    pub fn is_loopback_endpoint(endpoint: &str) -> bool {
        LocalEngineConfig::parse_http_endpoint_url(endpoint)
            .map(|u| LocalEngineConfig::is_loopback_url(&u))
            .unwrap_or(false)
    }

    #[cfg(test)]
    pub async fn probe_backends(&self, cfg: &LocalEngineConfig) -> Vec<DiscoveredBackend> {
        self.probe_backends_filtered(cfg, false).await
    }

    /// H-06 + M-09: Strictly loopback-only backend discovery for local shootouts and `--local-only` flows.
    pub async fn probe_backends_loopback(&self, cfg: &LocalEngineConfig) -> Vec<DiscoveredBackend> {
        self.probe_backends_filtered(cfg, true).await
    }

    async fn probe_backends_filtered(
        &self,
        cfg: &LocalEngineConfig,
        loopback_only: bool,
    ) -> Vec<DiscoveredBackend> {
        let primary_key = cfg
            .effective_api_key()
            .map(str::to_string);
        let coder_lane_cfg = cfg.for_coder_role();
        let coder_key = coder_lane_cfg
            .effective_api_key()
            .map(str::to_string);

        // N-M02: Carry each candidate's scoped bearer credential BEFORE deduplication and
        // deduplicate by `(canonical_endpoint_identity, cred_fingerprint)` so primary & coder lanes
        // sharing an endpoint with different tokens are probed and evaluated independently!
        let mut candidates: Vec<(String, String, Option<String>)> = Vec::new();
        // H-07: Validate endpoints BEFORE probing so invalid or plaintext remote `http://` URLs
        // (even if inherited from an older config.toml) are NEVER dialed!
        if let Ok(configured) =
            LocalEngineConfig::parse_and_validate_endpoint(&cfg.endpoint, &cfg.mode, loopback_only)
        {
            candidates.push(("configured".to_string(), configured, primary_key.clone()));
        }
        // P1 Dual-Lane + N-M02: Probe effective coder lane (explicit `coder_endpoint` OR inherited
        // endpoint with distinct `coder_api_key`) with its own effective credential!
        if cfg.coder_endpoint.is_some() || cfg.coder_model.is_some() || cfg.coder_api_key.is_some() {
            if let Ok(norm_cep) = LocalEngineConfig::parse_and_validate_endpoint(
                &coder_lane_cfg.endpoint,
                &coder_lane_cfg.mode,
                loopback_only,
            ) {
                candidates.push(("coder-lane".to_string(), norm_cep, coder_key.clone()));
            }
        }
        // H-07 Hermetic discovery: in test builds, probe ONLY explicitly configured endpoints so
        // unit/integration tests NEVER contact local production daemons on default ports!
        if !cfg!(test) {
            candidates.push(("magnitude".to_string(), "http://127.0.0.1:10100/inference/v1".to_string(), None));
            candidates.push(("llama-server".to_string(), "http://127.0.0.1:8080/v1".to_string(), None));
            candidates.push(("lm-studio".to_string(), "http://127.0.0.1:1234/v1".to_string(), None));
            candidates.push(("ollama".to_string(), "http://127.0.0.1:11434/v1".to_string(), None));
        }
        #[cfg(test)]
        for (name, ep) in &self.test_extra_anon_candidates {
            if !loopback_only || Self::is_loopback_endpoint(ep) {
                candidates.push((name.clone(), ep.clone(), None));
            }
        }
        // H-08 + N-M02: Deduplicate by `(canonical_endpoint_identity, cred_fingerprint)` keeping first label!
        let mut seen = std::collections::HashSet::new();
        candidates.retain(|(_, ep, key)| {
            let ep_key = LocalEngineConfig::canonical_endpoint_identity(ep)
                .unwrap_or_else(|| ep.trim().trim_end_matches('/').to_string());
            let cfp = cred_fingerprint(key.as_deref());
            seen.insert((ep_key, cfp))
        });
        // L-05 / H-07 Complete Network Hermeticity: Under `cfg!(test)`, NEVER send live HTTP probes
        // to default developer production ports (`:11434`, `:10100`, `:8080`, `:1234`) even when a
        // unit test explicitly stores those canonical endpoints in config! Ephemeral mock ports (`:0`) still run!
        if cfg!(test) {
            candidates.retain(|(_, ep, _)| {
                let port = LocalEngineConfig::parse_http_endpoint_url(ep)
                    .ok()
                    .and_then(|u| u.port_or_known_default());
                !matches!(port, Some(11434 | 10100 | 8080 | 1234))
            });
        }

        // H-01 + H-07: Always disable HTTP redirects on BOTH loopback AND remote discovery probes!
        let loopback_probe = Client::builder()
            .timeout(Duration::from_millis(900))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap_or_else(|_| self.loopback_client.clone());
        let remote_probe = Client::builder()
            .timeout(Duration::from_millis(900))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| self.client.clone());

        let mut handles = Vec::new();
        for (name, ep, probe_key) in candidates {
            let c = if loopback_only || Self::is_loopback_endpoint(&ep) {
                loopback_probe.clone()
            } else {
                remote_probe.clone()
            };
            let cfp = cred_fingerprint(probe_key.as_deref());
            let outbound_counter = self.outbound_requests.clone();
            handles.push(tokio::spawn(async move {
                let t0 = Instant::now();
                let url = format!("{}/models", ep.trim_end_matches('/'));
                let mut req = c.get(&url);
                if let Some(ref k) = probe_key {
                    req = req.bearer_auth(k);
                }
                outbound_counter.fetch_add(1, Ordering::SeqCst);
                match req.send().await {
                    Ok(resp) if resp.status().is_success() => {
                        // P0 + M-02 + C2-M02: Streaming bounded `/models` JSON schema validation (<= 2 MiB, <= 256 models).
                        let parsed_models = read_response_bytes_bounded(resp, 2 * 1024 * 1024)
                            .await
                            .ok()
                            .and_then(|bytes| parse_openai_models_metadata(&bytes));
                        if let Some((models, labels, efforts)) = parsed_models {
                            if !labels.is_empty() {
                                crate::config::cache_magnitude_model_labels(&labels);
                            }
                            if !efforts.is_empty() {
                                crate::config::cache_magnitude_model_efforts(&efforts);
                            }
                            DiscoveredBackend {
                                name,
                                endpoint: ep,
                                online: true,
                                models,
                                latency_ms: t0.elapsed().as_millis() as u64,
                                cred_fingerprint: cfp,
                            }
                        } else {
                            DiscoveredBackend {
                                name,
                                endpoint: ep,
                                online: false,
                                models: vec![],
                                latency_ms: t0.elapsed().as_millis() as u64,
                                cred_fingerprint: cfp,
                            }
                        }
                    }
                    _ => DiscoveredBackend {
                        name,
                        endpoint: ep,
                        online: false,
                        models: vec![],
                        latency_ms: t0.elapsed().as_millis() as u64,
                        cred_fingerprint: cfp,
                    },
                }
            }));
        }

        let mut out = Vec::new();
        for h in handles {
            if let Ok(b) = h.await {
                out.push(b);
            }
        }
        out
    }

    /// C11-M04: Single credential-qualified backend lookup matching `(endpoints_equal, cred_fingerprint)`
    /// independently of descriptive probe labels (`configured`, `coder-lane`, `magnitude`) so shared
    /// authenticated primary/coder endpoints never lose inventory after deduplication!
    pub fn find_backend_for_lane<'a>(
        backends: &'a [DiscoveredBackend],
        lane_cfg: &LocalEngineConfig,
        loopback_only: bool,
    ) -> Option<&'a DiscoveredBackend> {
        let ep = crate::config::EquinoxConfig::try_normalize_local_endpoint(
            &lane_cfg.endpoint,
            &lane_cfg.mode,
        )
        .ok()
        .filter(|e| !loopback_only || Self::is_loopback_endpoint(e))?;
        let fp = cred_fingerprint(lane_cfg.effective_api_key());
        backends.iter().find(|b| {
            LocalEngineConfig::endpoints_equal(&b.endpoint, &ep) && b.cred_fingerprint == fp
        })
    }

    /// C11-M04: Unified Magnitude backend lookup shared across runtime status, setup status,
    /// model catalog recommendations, and live topology so all views agree on reachability,
    /// endpoint, and authenticated `/models` inventory!
    pub fn find_magnitude_backend_for_config<'a>(
        backends: &'a [DiscoveredBackend],
        cfg: &LocalEngineConfig,
    ) -> (Option<&'a DiscoveredBackend>, String) {
        let coder_cfg = cfg.for_coder_role();
        if LocalEngineConfig::is_magnitude_endpoint(&coder_cfg.endpoint) {
            return (
                Self::find_backend_for_lane(backends, &coder_cfg, false),
                coder_cfg.endpoint,
            );
        }
        if LocalEngineConfig::is_magnitude_endpoint(&cfg.endpoint) {
            return (
                Self::find_backend_for_lane(backends, cfg, false),
                cfg.endpoint.clone(),
            );
        }
        let anon_fp = cred_fingerprint(None);
        let passive = backends
            .iter()
            .find(|b| {
                b.online
                    && b.cred_fingerprint == anon_fp
                    && (b.name == "magnitude"
                        || LocalEngineConfig::is_magnitude_endpoint(&b.endpoint))
            })
            .or_else(|| {
                backends.iter().find(|b| {
                    b.cred_fingerprint == anon_fp
                        && (b.name == "magnitude"
                            || LocalEngineConfig::is_magnitude_endpoint(&b.endpoint))
                })
            });
        let ep = passive
            .map(|b| b.endpoint.clone())
            .unwrap_or_else(|| "http://127.0.0.1:10100/inference/v1".to_string());
        (passive, ep)
    }

    pub async fn status(&self, cfg: &LocalEngineConfig) -> EngineRuntimeStatus {
        self.status_scoped(cfg, false).await
    }

    /// N-M02 + M-11: Single shared primary-backend eligibility selector used identically by
    /// `status_scoped()` AND `ensure_ready_scoped()` so `local_ready` NEVER advertises an unusable
    /// primary engine (e.g. an offline primary paired with an online remote coder lane)!
    fn select_primary_online_backend<'a>(
        cfg: &LocalEngineConfig,
        backends: &'a [DiscoveredBackend],
        configured_ep: &str,
        managed_identity_matches: bool,
    ) -> Option<(&'a DiscoveredBackend, String)> {
        let wants_magnitude = LocalEngineConfig::is_magnitude_endpoint(configured_ep);
        // F-M05: Honor explicit `primary_backend = "ollama"` on custom ports / prefixed gateways too,
        // matching chat dispatch so an offline custom-port Ollama NEVER falls through to another daemon!
        let explicit_primary_ollama = cfg
            .primary_backend
            .as_deref()
            .map(|b| b.eq_ignore_ascii_case("ollama"))
            .unwrap_or(false)
            && !wants_magnitude
            && !LocalEngineConfig::is_lm_studio_endpoint(configured_ep)
            && !LocalEngineConfig::is_llama_server_endpoint(configured_ep);
        let wants_ollama = (LocalEngineConfig::is_ollama_endpoint(configured_ep)
            || explicit_primary_ollama)
            && cfg.mode != "managed_llama_server";

        let primary_cred_fp = cred_fingerprint(cfg.effective_api_key());
        if !configured_ep.is_empty() {
            if let Some(exact) = backends.iter().find(|b| {
                b.online
                    && LocalEngineConfig::endpoints_equal(&b.endpoint, configured_ep)
                    && b.cred_fingerprint == primary_cred_fp
            }) {
                if cfg.mode == "managed_llama_server" {
                    if !managed_identity_matches {
                        return None;
                    }
                    let model = managed_model_matches_advertised(
                        &exact.models,
                        &cfg.model,
                        cfg.model_path.as_deref(),
                    )?;
                    return Some((exact, model));
                }
                if let Ok(model) = resolve_model_for_endpoint(
                    &exact.models,
                    &cfg.model,
                    &exact.endpoint,
                    cfg.primary_backend.as_deref(),
                    false,
                ) {
                    return Some((exact, model));
                }
                return None;
            }
        }

        if wants_magnitude || cfg.mode == "managed_llama_server" || cfg.mode == "external" {
            return None;
        }
        if wants_ollama {
            if LocalEngineConfig::is_canonical_default_ipv4_ollama_endpoint(configured_ep) {
                if let Some(b) = backends.iter().find(|b| {
                    b.name == "ollama"
                        && b.online
                        && b.cred_fingerprint == primary_cred_fp
                        && LocalEngineConfig::is_canonical_default_ipv4_ollama_endpoint(&b.endpoint)
                }) {
                    if let Ok(model) = resolve_model_for_endpoint(
                        &b.models,
                        &cfg.model,
                        &b.endpoint,
                        Some("ollama"),
                        false,
                    ) {
                        return Some((b, model));
                    }
                }
            }
            return None;
        }
        // `mode == "auto"` fallback: strictly loopback, strictly NOT `"coder-lane"`, and NEVER
        // bypassing configured primary credentials with an anonymous probe on the SAME endpoint (`C10-M03`)!
        if cfg.mode == "auto" {
            if let Some(b) = backends.iter().find(|b| {
                b.online
                    && b.name != "coder-lane"
                    && Self::is_loopback_endpoint(&b.endpoint)
                    && (configured_ep.is_empty()
                        || !LocalEngineConfig::endpoints_equal(&b.endpoint, configured_ep)
                        || b.cred_fingerprint == primary_cred_fp)
            }) {
                let model = resolve_model_for_endpoint(
                    &b.models,
                    &cfg.model,
                    &b.endpoint,
                    None,
                    false,
                )
                    .unwrap_or_else(|_| pick_preferred_model(&b.models, &cfg.model));
                return Some((b, model));
            }
        }
        None
    }

    /// M-05 + N-M02: Scoped status check propagating `loopback_only` and applying the EXACT same
    /// primary eligibility rules as inference, while reporting `coder_ready` separately!
    pub async fn status_scoped(
        &self,
        cfg: &LocalEngineConfig,
        loopback_only: bool,
    ) -> EngineRuntimeStatus {
        let backends = self.probe_backends_filtered(cfg, loopback_only).await;
        let mut st = self.inner.write().await;

        // Clean up exited managed process if any
        if let Some(m) = st.managed.as_mut() {
            if let Ok(Some(_)) = m.child.try_wait() {
                st.managed = None;
                st.status = "idle_unloaded".to_string();
            }
        }

        let configured_ep = crate::config::EquinoxConfig::try_normalize_local_endpoint(&cfg.endpoint, &cfg.mode)
            .ok()
            .filter(|ep| !loopback_only || Self::is_loopback_endpoint(ep))
            .unwrap_or_default();
        let managed_identity_matches = match (&st.managed, cfg.model_path.as_deref()) {
            (Some(m), Some(mp)) if !mp.trim().is_empty() => {
                let norm_mp = mp.replace('\\', "/").to_ascii_lowercase();
                m.model.eq_ignore_ascii_case(&cfg.model) && m.model_path.eq_ignore_ascii_case(&norm_mp)
            }
            (Some(m), _) => m.model.eq_ignore_ascii_case(&cfg.model),
            (None, _) => true,
        };

        let primary_match = Self::select_primary_online_backend(
            cfg,
            &backends,
            &configured_ep,
            managed_identity_matches,
        );
        // N-M02: Explicitly revoke stale `ready` status whenever live primary eligibility fails
        // (EVEN if a tracked managed child is still alive, keeping process liveness separate from readiness)!
        if let Some((online, resolved_model)) = primary_match {
            st.status = "ready".to_string();
            st.active_endpoint = online.endpoint.clone();
            st.active_model = resolved_model;
        } else if st.status != "loading" {
            st.status = if st.managed.is_some() {
                if !managed_identity_matches {
                    "idle_unloaded".to_string()
                } else {
                    "offline".to_string()
                }
            } else if cfg.model_path.is_some() {
                "idle_unloaded".to_string()
            } else {
                "offline".to_string()
            };
        }

        // N-M02 + H-08 + C10-M03 + C11-M03 + C11-M04: Compute dedicated coder-lane availability
        // using shared credential-qualified lookup AND explicit inventory-membership predicate
        // (NEVER falling back to an unrelated model via `pick_preferred_model`)!
        let coder_cfg = cfg.for_coder_role();
        let matched_coder = Self::find_backend_for_lane(&backends, &coder_cfg, loopback_only)
            .filter(|b| b.online);
        let coder_online = matched_coder.is_some();
        let coder_model_present = matched_coder
            .map(|b| {
                model_present_in_inventory(
                    &b.models,
                    &coder_cfg.model,
                    &b.endpoint,
                    &coder_cfg.mode,
                    coder_cfg.primary_backend.as_deref(),
                    coder_cfg.model_path.as_deref(),
                )
            })
            .unwrap_or(false);
        let coder_lazy_load_capable = matched_coder
            .map(|b| {
                LocalEngineConfig::is_magnitude_endpoint(&b.endpoint)
                    && !coder_cfg.model.trim().is_empty()
                    && b.models.is_empty()
            })
            .unwrap_or(false);
        let coder_ready = coder_online && coder_model_present;

        EngineRuntimeStatus {
            status: st.status.clone(),
            mode: cfg.mode.clone(),
            active_endpoint: st.active_endpoint.clone(),
            active_model: st.active_model.clone(),
            coder_ready,
            coder_online,
            coder_model_present,
            coder_lazy_load_capable,
            managed_pid: st.managed.as_ref().and_then(|m| m.pid),
            idle_seconds: st.last_used.map(|t| t.elapsed().as_secs()),
            idle_unload_secs: cfg.idle_unload_secs,
            ple_configured: cfg
                .ple_path
                .as_ref()
                .map(|p| !p.trim().is_empty())
                .unwrap_or(false),
            discovered_backends: backends,
            last_error: st.last_error.clone(),
        }
    }

    /// H-03: Verifies whether the EXACT target `cfg.model` is ACTUALLY resident in memory on its backend
    /// (distinct from daemon `/models` reachability!). Cold/lazy Magnitude models ALWAYS return `false`
    /// so spill-aware RAM admission is never bypassed!
    pub async fn is_model_resident(&self, cfg: &LocalEngineConfig) -> bool {
        let norm_ep = crate::config::EquinoxConfig::normalize_local_endpoint(&cfg.endpoint, &cfg.mode);
        let want_model = cfg.model.trim();
        if want_model.is_empty() {
            return false;
        }
        // R7 + Codex R26 P1 #2: Report Magnitude resident ONLY when BOTH local/IPC residency AND
        // the live Magnitude `/health` boot identity (`id:pid`) match (so an independently restarted
        // Magnitude daemon NEVER bypasses cold-load RAM admission!).
        if LocalEngineConfig::is_magnitude_endpoint(&norm_ep) {
            return self
                .is_magnitude_confirmed_warm_for_endpoint(
                    &norm_ep,
                    want_model,
                    Self::MAGNITUDE_WARM_WINDOW_SECS,
                )
                .await;
        }
        // Managed llama-server: resident ONLY if managed child is alive and loaded with this exact model.
        if cfg.mode == "managed_llama_server" || LocalEngineConfig::is_llama_server_endpoint(&norm_ep) {
            let mut st = self.inner.write().await;
            if let Some(m) = st.managed.as_mut() {
                if let Ok(Some(_)) = m.child.try_wait() {
                    st.managed = None;
                    st.status = "idle_unloaded".to_string();
                    return false;
                }
                return st.status == "ready" && st.active_model.eq_ignore_ascii_case(want_model);
            }
            return false;
        }
        // Ollama: inspect bounded `/api/ps` on the resolved Ollama origin (including custom-port `primary_backend = "ollama"`)!
        let is_ollama_cfg = LocalEngineConfig::is_ollama_endpoint(&norm_ep)
            || (cfg
                .primary_backend
                .as_deref()
                .map(|b| b.eq_ignore_ascii_case("ollama"))
                .unwrap_or(false)
                && !LocalEngineConfig::is_magnitude_endpoint(&norm_ep)
                && !LocalEngineConfig::is_lm_studio_endpoint(&norm_ep)
                && !LocalEngineConfig::is_llama_server_endpoint(&norm_ep));
        if is_ollama_cfg {
            if cfg!(test) && self.ollama_base_override.is_none() {
                // In tests, only query explicit non-default ephemeral mock ports.
                if norm_ep.contains(":11434") {
                    return false;
                }
            }
            let base = self
                .ollama_base_override
                .as_deref()
                .and_then(LocalEngineConfig::canonicalize_native_ollama_base)
                .or_else(|| LocalEngineConfig::ollama_native_api_base_from_endpoint(&norm_ep));
            if let Some(base) = base {
                if let OllamaInventoryProbe::Ready(loaded) = self.probe_ollama_inventory(&base).await {
                    return loaded.iter().any(|m| ollama_model_matches(m, want_model));
                }
            }
            return false;
        }
        false
    }

    /// H-05 + H4: Shared preventive cold-load RAM admission check preserving operator-configured
    /// `routing.min_free_ram_mb`, GPU offload policy (`gpu_layers`), and fresh host RAM.
    /// When `captured_policy` is supplied from an earlier config snapshot, ANY live policy update
    /// (`min_free_ram_policy_epoch` changed) takes strict precedence over the stale snapshot!
    #[allow(clippy::too_many_arguments)]
    fn check_cold_load_ram_admission_for(
        &self,
        cfg: &LocalEngineConfig,
        endpoint: &str,
        model: &str,
        force_managed_mode: bool,
        resident_now: bool,
        captured_policy: Option<(u64, u64)>,
        context_label: &str,
    ) -> Result<()> {
        let mut resolved_eq = crate::config::EquinoxConfig::default();
        let current_epoch = self.min_free_ram_policy_epoch.load(Ordering::SeqCst);
        let live_reserve = self.configured_min_free_ram_mb.load(Ordering::SeqCst);
        resolved_eq.routing.min_free_ram_mb = match captured_policy {
            Some((captured_mb, entry_epoch)) if current_epoch == entry_epoch => {
                live_reserve.max(captured_mb)
            }
            _ => live_reserve,
        };
        resolved_eq.local_engine = cfg.clone();
        if force_managed_mode {
            resolved_eq.local_engine.mode = "managed_llama_server".to_string();
        }
        resolved_eq.local_engine.endpoint = endpoint.to_string();
        resolved_eq.local_engine.model = model.to_string();
        resolved_eq.local_engine.coder_model = None;
        resolved_eq.local_engine.coder_endpoint = None;
        resolved_eq.local_engine.coder_backend = None;
        let fresh_ram = self
            .ram_available_override_mb
            .unwrap_or_else(crate::config::fresh_ram_available_mb);
        let vram_total = self
            .effective_vram_mb()
            .or_else(|| crate::config::detect_hardware().gpu.map(|g| g.vram_total_mb));
        if let Err((min_ram, spill_mb)) = crate::worker::evaluate_cold_load_ram_admission(
            &resolved_eq,
            resident_now,
            fresh_ram,
            vram_total,
        ) {
            return Err(anyhow!(
                "Proteção anti-crash: RAM livre ({:.1} GB) abaixo do mínimo seguro ({:.1} GB · spill ~{:.1} GB) para {context_label} (`{model}`).",
                fresh_ram as f64 / 1024.0,
                min_ram as f64 / 1024.0,
                spill_mb as f64 / 1024.0
            ));
        }
        Ok(())
    }

    /// H-03 + F-M01: Centralized fail-closed cross-process managed `llama-server` owner check — validates
    /// BOTH `ipc_managed_pid_before` (independent of active lane) AND any `startup_pending_owner_pid`
    /// + `startup_pending_bin_name` left behind if another process crashed between `cmd.spawn()` and PID publication!
    fn guard_foreign_managed_owner_with_pending(
        &self,
        ipc_managed_pid_before: Option<u32>,
        ipc_startup_pending_owner: Option<u32>,
        ipc_startup_pending_bin: Option<&str>,
        local_live_managed_pid: Option<u32>,
        action_desc: &str,
    ) -> Result<()> {
        if let Some(foreign_pid) = ipc_managed_pid_before {
            if Some(foreign_pid) != local_live_managed_pid && is_os_pid_alive(foreign_pid) {
                return Err(anyhow!(
                    "GPU Residency Coordinator (fail-closed): outro processo Equinox mantém `llama-server` ativo (PID {foreign_pid}) nesta GPU — descarregue-o antes de {action_desc}."
                ));
            }
        }
        if let Some(pending_owner) = ipc_startup_pending_owner {
            if pending_owner != std::process::id() {
                if is_os_pid_alive(pending_owner) {
                    return Err(anyhow!(
                        "GPU Residency Coordinator (fail-closed): outro processo Equinox (PID {pending_owner}) está iniciando `llama-server` nesta GPU — aguarde concluir antes de {action_desc}."
                    ));
                }
                let orphan_alive = self
                    .orphan_llama_override
                    .unwrap_or_else(|| has_live_managed_process(ipc_startup_pending_bin));
                if orphan_alive {
                    let bin_label = ipc_startup_pending_bin.unwrap_or("llama-server");
                    return Err(anyhow!(
                        "GPU Residency Coordinator (fail-closed): processo Equinox anterior (PID {pending_owner}) foi interrompido durante o spawn de `{bin_label}` e há instância gerenciada ativa órfã — encerre-a antes de {action_desc}."
                    ));
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    async fn evict_and_reconcile_owned_ollama(
        &self,
        cfg: &LocalEngineConfig,
        residency_w: &mut ResidencyState,
    ) -> Result<usize> {
        self.evict_and_reconcile_owned_ollama_with_ipc(cfg, residency_w, None)
            .await
    }

    /// H-04 + H3 + M8 + F-M07 + C10-M04: Centralized multi-origin Ollama eviction + PRE-EVICTION
    /// ownership invalidation, epoch bump, AND cross-process persistent `unresolved_ollama_origins`!
    /// Any origin that was previously owned, externally occupied, or already unresolved requires
    /// positively verified empty `/api/ps` before leaving `unresolved_ollama_origins` (persisted in
    /// the cross-process IPC record so restarts NEVER lose unresolved origins!). Upon verified empty
    /// reconciliation, ALL obsolete external-ownership records for that origin are also purged!
    async fn evict_and_reconcile_owned_ollama_with_ipc(
        &self,
        cfg: &LocalEngineConfig,
        residency_w: &mut ResidencyState,
        mut ipc_excl: Option<&mut CrossProcessGpuLock>,
    ) -> Result<usize> {
        if let Some(ref lk) = ipc_excl {
            sync_residency_from_authoritative_ipc(residency_w, lk);
        }
        Self::reanchor_retained_magnitude_origin_if_ipc_lost(residency_w, ipc_excl.as_deref_mut())?;
        let bases = self.ollama_bases_for_eviction(cfg, residency_w);
        let mut total_evicted = 0usize;
        for ollama_base in bases {
            let owned_for_origin: std::collections::HashSet<String> = residency_w
                .owned_ollama_models
                .iter()
                .filter(|(o, _)| o == &ollama_base)
                .map(|(_, m)| m.clone())
                .collect();
            let was_active_or_unresolved = !owned_for_origin.is_empty()
                || residency_w.unresolved_ollama_origins.contains(&ollama_base)
                || residency_w
                    .externally_owned_ollama_models
                    .iter()
                    .any(|(o, _)| o == &ollama_base);
            // F-M07 + H3 + C10-M04 + C11-M05 + C12-M04: Clear local AND persisted ownership for
            // `ollama_base` atomically BEFORE any destructive unload or verification so a failed
            // or interrupted eviction NEVER leaves stale ownership on disk for future hydration!
            residency_w
                .owned_ollama_models
                .retain(|(o, _)| o != &ollama_base);
            residency_w.ownership_epoch = residency_w.ownership_epoch.wrapping_add(1);
            if was_active_or_unresolved {
                residency_w.unresolved_ollama_origins.insert(ollama_base.clone());
                if let Some(lk) = ipc_excl.as_deref_mut() {
                    lk.set_unresolved_ollama_origins(&residency_w.unresolved_ollama_origins);
                    lk.set_owned_ollama_models(&residency_w.owned_ollama_models);
                    lk.bump_ollama_origin_generation(&ollama_base);
                    lk.persist_current_state()?;
                    commit_ipc_sync(residency_w, lk);
                }
            }
            match self
                .evict_ollama_models_at(&ollama_base, &owned_for_origin, was_active_or_unresolved)
                .await
            {
                Ok(evicted) => {
                    // F-M07 + C10-M04 + C11-M05 + C12-M04: Clear from `unresolved_ollama_origins`
                    // AND purge obsolete external ownership records ONLY after verified empty
                    // reconciliation, advancing per-origin generation & propagating IPC errors!
                    residency_w.unresolved_ollama_origins.remove(&ollama_base);
                    residency_w
                        .externally_owned_ollama_models
                        .retain(|(o, _)| o != &ollama_base);
                    if residency_w.last_known_ollama_origin.as_deref() == Some(ollama_base.as_str()) {
                        residency_w.last_known_ollama_origin = None;
                    }
                    if let Some(lk) = ipc_excl.as_deref_mut() {
                        lk.set_unresolved_ollama_origins(&residency_w.unresolved_ollama_origins);
                        lk.set_owned_ollama_models(&residency_w.owned_ollama_models);
                        lk.persist_current_state()?;
                        commit_ipc_sync(residency_w, lk);
                    }
                    total_evicted = total_evicted.saturating_add(evicted);
                }
                Err(e) => {
                    residency_w.unresolved_ollama_origins.insert(ollama_base.clone());
                    if let Some(lk) = ipc_excl.as_deref_mut() {
                        lk.set_unresolved_ollama_origins(&residency_w.unresolved_ollama_origins);
                        if let Err(pe) = lk.persist_current_state() {
                            return Err(anyhow!(
                                "{e}; falha adicional ao persistir estado IPC de GPU: {pe}"
                            ));
                        }
                        commit_ipc_sync(residency_w, lk);
                    }
                    return Err(e);
                }
            }
        }
        Ok(total_evicted)
    }

    /// H-05 + H4: Full-config managed startup entry point that honors `full_cfg.routing.min_free_ram_mb`
    /// WITHOUT clobbering a newer live operator reserve!
    pub async fn start_managed_for_config(
        &self,
        full_cfg: &crate::config::EquinoxConfig,
    ) -> Result<EngineRuntimeStatus> {
        let entry_epoch = self.min_free_ram_policy_epoch.load(Ordering::SeqCst);
        self.start_managed_scoped_with_min_ram(
            &full_cfg.local_engine,
            false,
            Some((full_cfg.routing.min_free_ram_mb, entry_epoch)),
        )
        .await
    }

    #[allow(dead_code)]
    pub async fn start_managed(&self, cfg: &LocalEngineConfig) -> Result<EngineRuntimeStatus> {
        self.start_managed_scoped_with_min_ram(cfg, false, None).await
    }

    pub async fn start_managed_scoped(
        &self,
        cfg: &LocalEngineConfig,
        loopback_only: bool,
    ) -> Result<EngineRuntimeStatus> {
        self.start_managed_scoped_with_min_ram(cfg, loopback_only, None).await
    }

    async fn start_managed_scoped_with_min_ram(
        &self,
        cfg: &LocalEngineConfig,
        loopback_only: bool,
        captured_policy: Option<(u64, u64)>,
    ) -> Result<EngineRuntimeStatus> {
        // H-07: Strictly validate endpoint before managed startup.
        LocalEngineConfig::parse_and_validate_endpoint(&cfg.endpoint, &cfg.mode, loopback_only)?;
        // Serialize concurrent cold starts so parallel Work Orders wait for the first load
        // instead of double-spawning llama-server or failing with "loading" status.
        let _start_guard = self.start_lock.lock().await;

        let model_path = cfg
            .model_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                anyhow!(
                    "model_path is not configured. Set local_engine.model_path in ~/.equinox/config.toml or use the Qwen4 Bootstrap wizard."
                )
            })?;
        // M-04: Use the SINGLE canonical `resolve_llama_server_bin` shared with `setup.rs` and `hooks.rs`!
        let bin = cfg
            .resolve_llama_server_bin()
            .ok_or_else(|| {
                let configured_hint = cfg
                    .llama_server_bin
                    .as_deref()
                    .unwrap_or("llama-server");
                anyhow!(
                    "Executável `llama-server` não encontrado (`{configured_hint}`). Instale ou configure `local_engine.llama_server_bin`."
                )
            })?
            .to_string_lossy()
            .to_string();

        // Never hijack Ollama's reserved port 11434 when spawning managed llama-server
        let raw_port = parse_port_from_url(&cfg.endpoint).unwrap_or(8080);
        let port = if raw_port == 11434 { 8080 } else { raw_port };
        let endpoint = format!("http://127.0.0.1:{port}/v1");

        let norm_req_model_path = model_path.replace('\\', "/").to_ascii_lowercase();
        let mut need_restart_mismatch = false;
        let mut check_existing_live = false;
        let mut existing_own_pid: Option<u32> = None;
        {
            let mut st = self.inner.write().await;
            if let Some(m) = st.managed.as_mut() {
                if let Ok(Some(_)) = m.child.try_wait() {
                    // H-03: Reap exited child immediately so stale handles NEVER count as live ownership!
                    st.managed = None;
                } else if m.model.eq_ignore_ascii_case(&cfg.model)
                    && m.model_path.eq_ignore_ascii_case(&norm_req_model_path)
                {
                    check_existing_live = true;
                } else {
                    // M-11: Existing managed child is serving a DIFFERENT GGUF/model -> restart cleanly!
                    need_restart_mismatch = true;
                }
            }
            if !need_restart_mismatch && !check_existing_live {
                existing_own_pid = st.managed.as_ref().and_then(|m| m.pid);
            }
        }
        // N-M02: Verify existing matching managed child is ACTUALLY live & ready before returning early;
        // if unresponsive or serving wrong model, fall through to clean restart!
        if check_existing_live {
            let st_now = self.status_scoped(cfg, loopback_only).await;
            if st_now.status == "ready" {
                return Ok(st_now);
            }
            need_restart_mismatch = true;
        }
        if need_restart_mismatch {
            self.unload_managed().await?;
        }

        // H-05 + H4: Preventive spill-aware cold-load RAM admission BEFORE GPU eviction or spawning `llama-server`!
        if let Err(e) = self.check_cold_load_ram_admission_for(
            cfg,
            &endpoint,
            &cfg.model,
            true,
            false,
            captured_policy,
            "iniciar motor gerenciado",
        ) {
            let mut st = self.inner.write().await;
            st.status = "idle_unloaded".to_string();
            st.last_error = Some(e.to_string());
            return Err(e);
        }

        {
            let mut st = self.inner.write().await;
            st.status = "loading".to_string();
            st.last_error = None;
        }

        let mut cmd = Command::new(&bin);
        cmd.arg("-m")
            .arg(model_path)
            .arg("--host")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string())
            .arg("-ctk")
            .arg(&cfg.kv_cache_type)
            .arg("-ctv")
            .arg(&cfg.kv_cache_type)
            .arg("--jinja")
            .arg("--no-reasoning-preserve");

        if cfg.gpu_layers < 0 {
            cmd.arg("-fit")
                .arg("on")
                .arg("-fitt")
                .arg("2048")
                .arg("-fitc")
                .arg(cfg.ctx_size.to_string());
        } else {
            cmd.arg("-c")
                .arg(cfg.ctx_size.to_string())
                .arg("-ngl")
                .arg(cfg.gpu_layers.to_string());
        }

        if let Some(ple) = cfg.ple_path.as_deref().filter(|s| !s.trim().is_empty()) {
            cmd.arg("--ple").arg(ple);
            if !cfg.lazy_mode.trim().is_empty() {
                cmd.arg("--lazy-mode").arg(&cfg.lazy_mode);
            }
        }
        if cfg.spec_mtp {
            cmd.arg("--spec-type").arg("draft-mtp");
        }
        for arg in &cfg.extra_args {
            cmd.arg(arg);
        }

        let log_path = crate::config::EquinoxConfig::home_dir().join("llama-server.log");
        let stderr_cfg = std::fs::File::create(&log_path)
            .map(Stdio::from)
            .unwrap_or_else(|_| Stdio::null());
        cmd.stdout(Stdio::null()).stderr(stderr_cfg).kill_on_drop(true);

        // C2-H03 + H-03 + H-04 + F-M01 + Codex R37 P1 #2: Acquire exclusive GPU lock, sync &
        // re-anchor any retained managed/Magnitude/Ollama state FIRST, then verify NO foreign Equinox
        // process owns an alive managed llama-server OR left an unresolved interrupted startup-pending marker!
        let mut residency_w = self.residency_lock.write().await;
        let mut ipc_excl = CrossProcessGpuLock::acquire(self.ipc_lock_path.clone(), true).await?;
        if let Some(ref lk) = ipc_excl {
            sync_residency_from_authoritative_ipc(&mut residency_w, lk);
        }
        if let Err(e) = Self::reanchor_retained_magnitude_origin_if_ipc_lost(
            &mut residency_w,
            ipc_excl.as_mut(),
        ) {
            let mut st = self.inner.write().await;
            st.status = "idle_unloaded".to_string();
            st.last_error = Some(e.to_string());
            return Err(e);
        }
        let ipc_managed_pid_before = ipc_excl
            .as_ref()
            .and_then(|lk| lk.observed_managed_pid)
            .or(residency_w.last_observed_managed_pid);
        let ipc_pending_before = ipc_excl
            .as_ref()
            .and_then(|lk| lk.observed_startup_pending_owner_pid)
            .or(residency_w.last_observed_startup_pending_owner_pid);
        let ipc_pending_bin_before = if ipc_excl
            .as_ref()
            .and_then(|lk| lk.observed_startup_pending_owner_pid)
            .is_some()
        {
            ipc_excl
                .as_ref()
                .and_then(|lk| lk.observed_startup_pending_bin_name.clone())
        } else {
            residency_w.last_observed_startup_pending_bin_name.clone()
        };
        if let Err(e) = self.guard_foreign_managed_owner_with_pending(
            ipc_managed_pid_before,
            ipc_pending_before,
            ipc_pending_bin_before.as_deref(),
            existing_own_pid,
            "iniciar outro llama-server gerenciado",
        ) {
            let mut st = self.inner.write().await;
            st.status = "idle_unloaded".to_string();
            st.last_error = Some(e.to_string());
            return Err(e);
        }
        let needs_mutual_exclusion = self.effective_vram_mb().map(|v| v <= 17_408).unwrap_or(true);
        let mut ipc_lane_before = ipc_excl
            .as_ref()
            .map(|lk| lk.observed_lane)
            .unwrap_or(ActiveGpuLane::None);
        if needs_mutual_exclusion {
            // Codex R28 P1 #3 + R33 P1 #1 + R35 P1 #1: Evict ALL resident/unresolved Magnitude
            // origins BEFORE spawning managed `llama-server` on <=16 GB GPUs!
            let mag_was_active = Self::was_magnitude_previously_active(
                &residency_w,
                ipc_lane_before,
                ipc_excl.as_ref(),
            );
            if mag_was_active {
                if let Err(e) = self
                    .evict_all_magnitude_origins_verified(
                        cfg,
                        &mut residency_w,
                        ipc_excl.as_mut(),
                        None,
                    )
                    .await
                {
                    let mut st = self.inner.write().await;
                    st.status = "idle_unloaded".to_string();
                    st.last_error = Some(e.to_string());
                    return Err(e);
                }
                if ipc_lane_before == ActiveGpuLane::Magnitude {
                    ipc_lane_before = ActiveGpuLane::None;
                }
            }
            if let Err(e) = self
                .evict_and_reconcile_owned_ollama_with_ipc(cfg, &mut residency_w, ipc_excl.as_mut())
                .await
            {
                let mut st = self.inner.write().await;
                st.status = "idle_unloaded".to_string();
                st.last_error = Some(e.to_string());
                return Err(e);
            }
        }
        // H-05 + H4: Recheck available RAM against the LATEST authoritative reserve IMMEDIATELY before `cmd.spawn()`!
        if let Err(e) = self.check_cold_load_ram_admission_for(
            cfg,
            &endpoint,
            &cfg.model,
            true,
            false,
            captured_policy,
            "iniciar motor gerenciado",
        ) {
            let mut st = self.inner.write().await;
            st.status = "idle_unloaded".to_string();
            st.last_error = Some(e.to_string());
            return Err(e);
        }

        // F-M01: Persist startup-pending owner PID AND exact executable basename BEFORE `cmd.spawn()`
        // so a crash between process creation and PID publication leaves a durable fail-closed marker
        // even for custom managed binary names like `llama-custom.exe`!
        let bin_file_name = std::path::Path::new(&bin)
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::to_string);
        if let Some(ref mut lk) = ipc_excl {
            lk.set_unresolved_ollama_origins(&residency_w.unresolved_ollama_origins);
            if let Err(e) = lk.write_state_with_pending(
                ActiveGpuLane::ManagedLlama,
                existing_own_pid,
                Some(std::process::id()),
                bin_file_name,
            ) {
                let mut st = self.inner.write().await;
                st.status = "offline".to_string();
                st.last_error = Some(format!("Falha ao registrar startup pendente IPC: {e}"));
                return Err(anyhow!("Falha ao registrar startup pendente IPC: {e}"));
            }
            commit_ipc_sync(&mut residency_w, lk);
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                if let Some(ref mut lk) = ipc_excl {
                    if lk.write_state(ipc_lane_before, existing_own_pid).is_ok() {
                        commit_ipc_sync(&mut residency_w, lk);
                    }
                }
                let mut st = self.inner.write().await;
                st.status = "offline".to_string();
                st.last_error = Some(format!("Failed to spawn {bin}: {e}"));
                return Err(anyhow!("Failed to spawn {bin}: {e}"));
            }
        };
        let pid = child.id();
        // H-03 + F-M01: Publish spawned child PID and clear startup-pending marker atomically!
        if let Some(ref mut lk) = ipc_excl {
            if let Err(e) = lk.write_state(ActiveGpuLane::ManagedLlama, pid) {
                let _ = child.kill().await;
                let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
                if lk.write_state(ipc_lane_before, existing_own_pid).is_ok() {
                    commit_ipc_sync(&mut residency_w, lk);
                }
                let mut st = self.inner.write().await;
                st.status = "offline".to_string();
                st.last_error = Some(format!("Falha ao persistir lock IPC de GPU: {e}"));
                return Err(anyhow!("Falha ao persistir lock IPC de GPU: {e}"));
            }
            commit_ipc_sync(&mut residency_w, lk);
        }
        residency_w.active_lane = ActiveGpuLane::ManagedLlama;
        residency_w.ownership_epoch = residency_w.ownership_epoch.wrapping_add(1);
        residency_w.last_reconciled_at = Some(Instant::now());

        {
            let mut st = self.inner.write().await;
            st.managed = Some(ManagedProcess {
                child,
                pid,
                endpoint: endpoint.clone(),
                model: cfg.model.clone(),
                model_path: norm_req_model_path,
            });
            st.active_endpoint = endpoint.clone();
            st.active_model = cfg.model.clone();
            st.last_used = Some(Instant::now());
        }

        // H-03 + M-11: Hold exclusive GPU lock through readiness polling, require child alive AND
        // verified model/GGUF match in `/models` JSON before publishing `ready`!
        let models_url = format!("{endpoint}/models");
        let probe = Client::builder()
            .timeout(Duration::from_secs(2))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()?;
        let mut became_ready = false;
        let mut early_err: Option<String> = None;
        for _ in 0..120 {
            {
                let mut st = self.inner.write().await;
                if let Some(m) = st.managed.as_mut() {
                    if let Ok(Some(exit)) = m.child.try_wait() {
                        st.managed = None;
                        st.status = "offline".to_string();
                        let msg = format!(
                            "llama-server exited early ({exit}). Check ~/.equinox/llama-server.log"
                        );
                        st.last_error = Some(msg.clone());
                        early_err = Some(msg);
                        residency_w.active_lane = ActiveGpuLane::None;
                        if let Some(ref mut lk) = ipc_excl {
                            let _ = lk.write_state(ActiveGpuLane::None, None);
                        }
                        break;
                    }
                }
            }
            if let Ok(resp) = probe.get(&models_url).send().await {
                if resp.status().is_success() {
                    let valid_models = read_response_bytes_bounded(resp, 512 * 1024)
                        .await
                        .ok()
                        .and_then(|b| parse_openai_models_response(&b));
                    if let Some(models) = valid_models {
                        if let Some(matched_id) = managed_model_matches_advertised(
                            &models,
                            &cfg.model,
                            Some(model_path),
                        ) {
                            let mut st = self.inner.write().await;
                            // Re-verify child is still alive before accepting readiness!
                            let still_alive = st
                                .managed
                                .as_mut()
                                .map(|m| m.child.try_wait().ok().flatten().is_none())
                                .unwrap_or(false);
                            if still_alive {
                                st.status = "ready".to_string();
                                st.active_model = matched_id;
                                st.last_used = Some(Instant::now());
                                became_ready = true;
                                break;
                            }
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        if !became_ready {
            let _ = self.unload_managed_unlocked().await;
            residency_w.active_lane = ActiveGpuLane::None;
            if let Some(ref mut lk) = ipc_excl {
                let _ = lk.write_state(ActiveGpuLane::None, None);
            }
            drop(ipc_excl);
            drop(residency_w);
            let reason = early_err.unwrap_or_else(|| {
                format!(
                    "llama-server não anunciou o modelo esperado `{}` em `{models_url}` dentro do tempo limite.",
                    cfg.model
                )
            });
            let mut st = self.inner.write().await;
            st.status = "offline".to_string();
            st.last_error = Some(reason.clone());
            return Err(anyhow!(reason));
        }
        drop(ipc_excl);
        drop(residency_w);

        Ok(self.status_scoped(cfg, loopback_only).await)
    }

    /// Internal managed unload used when caller ALREADY holds `residency_lock.write()` (`C2-H04` + `H-03`):
    /// returns `Ok(Some(live_pid))` ONLY when a LIVE child process was actually stopped (stale already-exited
    /// child handles return `Ok(None)` so foreign-owner checks are NEVER bypassed!).
    async fn unload_managed_unlocked(&self) -> Result<Option<u32>> {
        let mut st = self.inner.write().await;
        if let Some(m) = st.managed.as_mut() {
            let was_alive = m.child.try_wait().ok().flatten().is_none();
            let live_pid = if was_alive { m.pid } else { None };
            if was_alive {
                m.child
                    .kill()
                    .await
                    .context("Falha ao encerrar processo gerenciado llama-server")?;
                match tokio::time::timeout(Duration::from_secs(5), m.child.wait()).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => {
                        return Err(anyhow!(
                            "Falha ao aguardar encerramento do llama-server gerenciado: {e}"
                        ));
                    }
                    Err(_) => {
                        return Err(anyhow!(
                            "Timeout aguardando encerramento do processo gerenciado llama-server."
                        ));
                    }
                }
            }
            st.managed = None;
            st.status = "idle_unloaded".to_string();
            st.last_used = None;
            return Ok(live_pid);
        }
        Ok(None)
    }

    /// H-06 + H-03: Atomically checks managed GGUF path containment AND stops the managed llama-server
    /// under a SINGLE lock acquisition sequence — returning `Ok(Some(endpoint))` if stopped, and
    /// preserving any foreign alive `managed_pid` in the IPC lockfile!
    pub async fn unload_managed_if_under_dir(&self, dir_root: &std::path::Path) -> Result<Option<String>> {
        let mut w = self.residency_lock.write().await;
        let mut ipc_excl = CrossProcessGpuLock::acquire(self.ipc_lock_path.clone(), true).await?;
        let mut st = self.inner.write().await;
        let matching_ep = st.managed.as_ref().and_then(|m| {
            if crate::setup::is_path_inside_dir(std::path::Path::new(&m.model_path), dir_root) {
                Some(m.endpoint.clone())
            } else {
                None
            }
        });
        let Some(ep) = matching_ep else {
            return Ok(None);
        };
        let mut stopped_live_pid = None;
        if let Some(m) = st.managed.as_mut() {
            let was_alive = m.child.try_wait().ok().flatten().is_none();
            if was_alive {
                stopped_live_pid = m.pid;
                m.child
                    .kill()
                    .await
                    .context("Falha ao encerrar processo gerenciado llama-server")?;
                match tokio::time::timeout(Duration::from_secs(5), m.child.wait()).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => {
                        return Err(anyhow!(
                            "Falha ao aguardar encerramento do llama-server gerenciado: {e}"
                        ));
                    }
                    Err(_) => {
                        return Err(anyhow!(
                            "Timeout aguardando encerramento do processo gerenciado llama-server."
                        ));
                    }
                }
            }
            st.managed = None;
            st.status = "idle_unloaded".to_string();
            st.last_used = None;
        }
        drop(st);
        if stopped_live_pid.is_some() {
            if w.active_lane == ActiveGpuLane::ManagedLlama {
                w.active_lane = ActiveGpuLane::None;
            }
            if let Some(ref mut lk) = ipc_excl {
                sync_residency_from_authoritative_ipc(&mut w, lk);
                Self::reanchor_retained_magnitude_origin_if_ipc_lost(&mut w, Some(lk))?;
                let foreign_alive = lk
                    .observed_managed_pid
                    .filter(|pid| Some(*pid) != stopped_live_pid && is_os_pid_alive(*pid));
                let next_lane = if lk.observed_lane == ActiveGpuLane::ManagedLlama && foreign_alive.is_none() {
                    ActiveGpuLane::None
                } else {
                    lk.observed_lane
                };
                lk.set_unresolved_ollama_origins(&w.unresolved_ollama_origins);
                lk.set_unresolved_magnitude_origins(&w.unresolved_magnitude_origins);
                lk.write_state_preserving_foreign_pending(next_lane, foreign_alive)?;
                commit_ipc_sync(&mut w, lk);
            }
        }
        Ok(Some(ep))
    }

    pub async fn unload_managed(&self) -> Result<bool> {
        // C2-H03 + H-03: Serialize manual/idle managed unload through the shared GPU residency write
        // guard + IPC lock, preserving any foreign alive `managed_pid` and foreign startup-pending marker!
        let mut w = self.residency_lock.write().await;
        let mut ipc_excl = CrossProcessGpuLock::acquire(self.ipc_lock_path.clone(), true).await?;
        let stopped_live_pid = self.unload_managed_unlocked().await?;
        if stopped_live_pid.is_some() {
            if w.active_lane == ActiveGpuLane::ManagedLlama {
                w.active_lane = ActiveGpuLane::None;
            }
            if let Some(ref mut lk) = ipc_excl {
                sync_residency_from_authoritative_ipc(&mut w, lk);
                Self::reanchor_retained_magnitude_origin_if_ipc_lost(&mut w, Some(lk))?;
                let foreign_alive = lk
                    .observed_managed_pid
                    .filter(|pid| Some(*pid) != stopped_live_pid && is_os_pid_alive(*pid));
                let next_lane = if lk.observed_lane == ActiveGpuLane::ManagedLlama && foreign_alive.is_none() {
                    ActiveGpuLane::None
                } else {
                    lk.observed_lane
                };
                lk.set_unresolved_ollama_origins(&w.unresolved_ollama_origins);
                lk.set_unresolved_magnitude_origins(&w.unresolved_magnitude_origins);
                lk.write_state_preserving_foreign_pending(next_lane, foreign_alive)?;
                commit_ipc_sync(&mut w, lk);
            }
        }
        Ok(stopped_live_pid.is_some())
    }

    pub async fn maybe_unload_if_idle(&self, idle_unload_secs: u64) -> bool {
        if idle_unload_secs == 0 || self.in_flight.load(Ordering::SeqCst) > 0 {
            return false;
        }
        let should_unload = {
            let st = self.inner.read().await;
            st.managed.is_some()
                && st
                    .last_used
                    .map(|t| t.elapsed().as_secs() >= idle_unload_secs)
                    .unwrap_or(false)
        };
        if should_unload {
            return self.unload_managed().await.unwrap_or(false);
        }
        false
    }

    /// Resolves the `magnitude` CLI executable from:
    /// 1) Side-by-side bundle dir next to the `equinox` binary (`<exe_dir>/magnitude/`);
    /// 2) Equinox managed bundle dir (`~/.equinox/bin/magnitude/`);
    /// 3) Official per-user Magnitude install folders;
    /// 4) `PATH`.
    pub fn find_magnitude_bin() -> Option<String> {
        let exe_name = if cfg!(windows) { "magnitude.exe" } else { "magnitude" };
        // 1. Official Magnitude CLI layout (`~/.magnitude/cli/current` -> `<version>/magnitude(.exe)`)
        //    (preferred because Magnitude's self-check requires this exact structure).
        if let Some(home) = dirs::home_dir() {
            let cli_root = home.join(".magnitude").join("cli");
            if let Ok(cur_ver) = std::fs::read_to_string(cli_root.join("current")) {
                let v = cur_ver.trim();
                if !v.is_empty() && !v.contains('/') && !v.contains('\\') && !v.contains("..") {
                    let p = cli_root.join(v).join(exe_name);
                    if p.is_file() {
                        return Some(p.to_string_lossy().to_string());
                    }
                }
            }
        }
        // 2. Bundled right next to `equinox` executable
        if let Ok(cur_exe) = std::env::current_exe() {
            if let Some(dir) = cur_exe.parent() {
                let p = dir.join("magnitude").join(exe_name);
                if p.is_file() {
                    return Some(p.to_string_lossy().to_string());
                }
            }
        }
        // 3. Official per-user install folders
        #[cfg(windows)]
        {
            let mut candidates = Vec::new();
            if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
                let la = std::path::PathBuf::from(local_app);
                candidates.push(la.join("Programs").join("Magnitude CLI").join("magnitude.exe"));
                candidates.push(la.join("Programs").join("Magnitude").join("magnitude.exe"));
                candidates.push(la.join("Magnitude").join("magnitude.exe"));
            }
            if let Some(home) = dirs::home_dir() {
                candidates.push(home.join(".magnitude").join("bin").join("magnitude.exe"));
                candidates.push(home.join(".local").join("bin").join("magnitude.exe"));
            }
            for p in candidates {
                if p.is_file() {
                    return Some(p.to_string_lossy().to_string());
                }
            }
        }
        #[cfg(not(windows))]
        if let Some(home) = dirs::home_dir() {
            for p in [
                home.join(".magnitude").join("bin").join("magnitude"),
                home.join(".local").join("bin").join("magnitude"),
            ] {
                if p.is_file() {
                    return Some(p.to_string_lossy().to_string());
                }
            }
        }
        // 4. System PATH
        if let Some(p) = crate::config::which_binary("magnitude") {
            return Some(p.to_string_lossy().to_string());
        }
        None
    }

    /// Returns `true` ONLY for canonical default loopback Magnitude origins
    /// (`http://127.0.0.1:10100` or `http://localhost:10100`, with empty or `/inference/v1` path).
    pub fn is_default_magnitude_origin(ep: &str) -> bool {
        let Ok(u) = LocalEngineConfig::parse_http_endpoint_url(ep) else {
            return false;
        };
        if !u.scheme().eq_ignore_ascii_case("http") {
            return false;
        }
        let host_ok = matches!(
            u.host_str().map(|h| h.to_ascii_lowercase()).as_deref(),
            Some("127.0.0.1") | Some("localhost")
        );
        if !host_ok || u.port() != Some(10100) {
            return false;
        }
        let p = u.path().trim_end_matches('/');
        p.is_empty() || p == "/inference/v1"
    }

    fn parse_magnitude_health_instance_id(body: &str) -> Option<String> {
        let val: serde_json::Value = serde_json::from_str(body).ok()?;
        let id_str = val
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let pid_str = val.get("pid").and_then(|v| {
            v.as_u64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
        });
        match (id_str, pid_str) {
            (Some(id), Some(pid)) => Some(format!("{id}:{pid}")),
            (Some(id), None) => Some(id.to_string()),
            (None, Some(pid)) => Some(format!("pid:{pid}")),
            (None, None) => None,
        }
    }

    async fn probe_magnitude_health_instance(&self, base: &str) -> (MagnitudeHealthProbe, Option<String>) {
        let clean = base.trim_end_matches('/');
        let health_url = format!("{clean}/health");
        match self
            .loopback_client
            .get(&health_url)
            // Windows loopback TCP SYN retries to an unbound port take ~2055ms before delivering
            // ConnectionRefused; use 4s so offline ports report `e.is_connect()` cleanly instead of timing out!
            .timeout(Duration::from_secs(4))
            .send()
            .await
        {
            Ok(resp) => {
                if resp.status().is_success() {
                    // Codex R33 P2 #9: Strictly cap `/health` body at 64 KiB inside the 2s timeout
                    // (oversized/incomplete/timed-out responses fail indeterminate as `Error`).
                    match tokio::time::timeout(
                        Duration::from_secs(2),
                        read_response_bytes_bounded(resp, 64 * 1024),
                    )
                    .await
                    {
                        Ok(Ok(bytes)) => {
                            let body = String::from_utf8_lossy(&bytes);
                            let instance_id = Self::parse_magnitude_health_instance_id(&body);
                            (MagnitudeHealthProbe::Ready, instance_id)
                        }
                        _ => (MagnitudeHealthProbe::Error, None),
                    }
                } else {
                    (MagnitudeHealthProbe::Error, None)
                }
            }
            Err(e) if crate::setup::is_reqwest_confirmed_connection_refused(&e) => {
                (MagnitudeHealthProbe::ConfirmedOffline, None)
            }
            Err(e) if (e.is_connect() || e.is_timeout()) && Self::is_loopback_endpoint(clean) => {
                // Codex R31 P1 #4: NEVER treat generic `e.is_connect()` (which includes TLS handshake
                // failures, expired certs, or DNS errors!) as `ConfirmedOffline`. Require an explicit
                // raw TCP `ConnectionRefused` on loopback — a live HTTPS/TLS or hanging server accepts
                // the TCP handshake (`Ok(_)`) and cleanly falls through to `MagnitudeHealthProbe::Error`!
                if let Ok(parsed) = LocalEngineConfig::parse_http_endpoint_url(clean) {
                    if let (Some(host), Some(port)) = (parsed.host_str(), parsed.port_or_known_default()) {
                        let clean_host = host.trim_matches(|c| c == '[' || c == ']');
                        match tokio::time::timeout(
                            Duration::from_millis(2600),
                            tokio::net::TcpStream::connect((clean_host, port)),
                        )
                        .await
                        {
                            Ok(Err(io_err)) if io_err.kind() == std::io::ErrorKind::ConnectionRefused => {
                                return (MagnitudeHealthProbe::ConfirmedOffline, None);
                            }
                            _ => {}
                        }
                    }
                }
                (MagnitudeHealthProbe::Error, None)
            }
            Err(_) => (MagnitudeHealthProbe::Error, None),
        }
    }

    async fn probe_magnitude_health(&self, base: &str) -> MagnitudeHealthProbe {
        self.probe_magnitude_health_instance(base).await.0
    }

    /// Auto-starts local default Magnitude (`magnitude serve`) ONLY on confirmed TCP refusal at
    /// `http://127.0.0.1:10100` (mirrors `try_start_ollama`). Never spawns on HTTP 401/500 or
    /// non-default/remote endpoints.
    pub async fn try_start_magnitude(&self) -> bool {
        let _start_guard = self.start_lock.lock().await;
        self.try_start_magnitude_at("http://127.0.0.1:10100").await
    }

    pub async fn is_default_magnitude_ready(&self) -> bool {
        matches!(
            self.probe_magnitude_health("http://127.0.0.1:10100").await,
            MagnitudeHealthProbe::Ready
        )
    }

    pub async fn is_default_magnitude_confirmed_offline(&self) -> bool {
        matches!(
            self.probe_magnitude_health("http://127.0.0.1:10100").await,
            MagnitudeHealthProbe::ConfirmedOffline
        )
    }

    pub async fn is_magnitude_endpoint_ready(&self, endpoint: &str) -> bool {
        let Some(u) = LocalEngineConfig::parse_http_endpoint_url(endpoint).ok() else {
            return false;
        };
        let Some(host) = u.host_str() else {
            return false;
        };
        let origin = match u.port() {
            Some(p) => format!("{}://{host}:{p}", u.scheme()),
            None => format!("{}://{host}", u.scheme()),
        };
        matches!(
            self.probe_magnitude_health(&origin).await,
            MagnitudeHealthProbe::Ready
        )
    }

    /// R7-WDDM + Codex R29 P1 #1 + R30 P1 #2 + P2 #6/#7:
    /// Symmetrically unloads Magnitude's active resident model when transitioning away from
    /// `ActiveGpuLane::Magnitude` on GPUs <= 16 GB.
    /// - Targets the exact persisted `recorded_mag_origin` first (never misprobing :10100 when a
    ///   custom Magnitude port like :10101 was loaded!).
    /// - Enforces ONE absolute 6s `stop_deadline` across child wait, kill+reap, AND pipe draining
    ///   (aborting reader tasks on timeout so an inherited descendant FD can never hang the GPU lock!).
    /// - Accepts ONLY `ConfirmedOffline` or strict exit code 0 (`status.success()`); rejects EVERY
    ///   non-zero exit fail-closed (zero ambiguous substring guessing!).
    async fn stop_magnitude_active_model_verified(
        &self,
        cfg: &LocalEngineConfig,
        recorded_mag_origin: Option<&str>,
    ) -> Result<()> {
        #[cfg(test)]
        {
            let _ = (cfg, recorded_mag_origin);
            return match self.test_magnitude_stop_override {
                Some(false) => Err(anyhow!(
                    "WDDM VRAM guard: falha ao descarregar modelo ativo no Magnitude — abortado fail-closed para evitar sobreposição de VRAM."
                )),
                Some(true) | None => Ok(()),
            };
        }
        #[cfg(not(test))]
        {
            use tokio::io::AsyncReadExt;
            // Codex R32 P1 #2: Strictly target the recorded previous Magnitude origin, falling back
            // ONLY to the legacy default `http://127.0.0.1:10100` (NEVER probing a newly configured
            // `cfg.coder_endpoint` that might be offline while `:10100` still holds VRAM!).
            let _ = cfg;
            let mag_origin = recorded_mag_origin
                .and_then(Self::magnitude_origin_from_endpoint)
                .unwrap_or_else(|| "http://127.0.0.1:10100".to_string());
            if matches!(
                tokio::time::timeout(
                    Duration::from_secs(3),
                    self.probe_magnitude_health(&mag_origin),
                )
                .await,
                Ok(MagnitudeHealthProbe::ConfirmedOffline)
            ) {
                return Ok(());
            }
            if !Self::is_default_magnitude_origin(&mag_origin) {
                return Err(anyhow!(
                    "WDDM VRAM guard: Magnitude ativo em origem customizada `{mag_origin}` (CLI `magnitude models stop` só controla :10100) — descarregue o modelo manualmente antes de trocar de motor."
                ));
            }
            let Some(bin) = Self::find_magnitude_bin() else {
                return Err(anyhow!(
                    "WDDM VRAM guard: Magnitude está online em {mag_origin}, mas o binário `magnitude` não foi encontrado para descarregar o modelo ativo — abortado fail-closed."
                ));
            };
            // Codex R30 P2 #7 + R31 P2 #11/#12: Single absolute 6s `stop_deadline` covering normal
            // wait (5s cap, reserving >=1s inside the 6s budget for start_kill + bounded reap),
            // supervised background reaping on overrun, AND abort-on-drop pipe reader guards so
            // timed-out/cancelled readers NEVER detach or leak FDs!
            let stop_deadline = Instant::now() + Duration::from_secs(6);
            let mut cmd = Command::new(&bin);
            cmd.args(["models", "stop"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            #[cfg(windows)]
            {
                cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
            }
            let mut child = cmd.spawn().with_context(|| {
                format!("WDDM VRAM guard: falha ao executar `{bin} models stop`")
            })?;
            struct AbortOnDrop(Option<tokio::task::JoinHandle<Vec<u8>>>);
            impl Drop for AbortOnDrop {
                fn drop(&mut self) {
                    if let Some(h) = self.0.take() {
                        h.abort();
                    }
                }
            }
            impl AbortOnDrop {
                async fn drain_until(&mut self, deadline: Instant) -> Vec<u8> {
                    let Some(ref mut h) = self.0 else {
                        return Vec::new();
                    };
                    let rem = deadline.saturating_duration_since(Instant::now());
                    match tokio::time::timeout(rem, &mut *h).await {
                        Ok(Ok(bytes)) => {
                            self.0 = None;
                            bytes
                        }
                        _ => {
                            if let Some(h) = self.0.take() {
                                h.abort();
                            }
                            Vec::new()
                        }
                    }
                }
                fn abort_now(&mut self) {
                    if let Some(h) = self.0.take() {
                        h.abort();
                    }
                }
            }
            let mut out_pipe = child.stdout.take();
            let mut err_pipe = child.stderr.take();
            let mut out_guard = AbortOnDrop(Some(tokio::spawn(async move {
                let mut buf = Vec::new();
                if let Some(ref mut r) = out_pipe {
                    let _ = r.take(8192).read_to_end(&mut buf).await;
                }
                buf
            })));
            let mut err_guard = AbortOnDrop(Some(tokio::spawn(async move {
                let mut buf = Vec::new();
                if let Some(ref mut r) = err_pipe {
                    let _ = r.take(8192).read_to_end(&mut buf).await;
                }
                buf
            })));
            let wait_budget = Duration::from_secs(5)
                .min(stop_deadline.saturating_duration_since(Instant::now()));
            match tokio::time::timeout(wait_budget, child.wait()).await {
                Ok(Ok(status)) => {
                    let out_bytes = out_guard.drain_until(stop_deadline).await;
                    let err_bytes = err_guard.drain_until(stop_deadline).await;
                    if status.success() {
                        tracing::info!(
                            "WDDM Mutual VRAM Exclusion: stopped active Magnitude model to release VRAM"
                        );
                        return Ok(());
                    }
                    let combined = format!(
                        "{} {}",
                        String::from_utf8_lossy(&out_bytes).trim(),
                        String::from_utf8_lossy(&err_bytes).trim()
                    )
                    .trim()
                    .to_string();
                    Err(anyhow!(
                        "WDDM VRAM guard: `magnitude models stop` falhou (exit {:?}: {}) — abortado fail-closed para evitar sobreposição de VRAM.",
                        status.code(),
                        if combined.is_empty() { "sem saída" } else { combined.as_str() }
                    ))
                }
                Ok(Err(e)) => {
                    out_guard.abort_now();
                    err_guard.abort_now();
                    let _ = child.start_kill();
                    let reap_rem = stop_deadline.saturating_duration_since(Instant::now());
                    if tokio::time::timeout(reap_rem, child.wait()).await.is_err() {
                        tokio::spawn(async move {
                            let _ = child.start_kill();
                            let _ = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
                        });
                    }
                    Err(anyhow!(
                        "WDDM VRAM guard: erro aguardando `magnitude models stop`: {e}"
                    ))
                }
                Err(_) => {
                    out_guard.abort_now();
                    err_guard.abort_now();
                    let _ = child.start_kill();
                    let reap_rem = stop_deadline.saturating_duration_since(Instant::now());
                    if tokio::time::timeout(reap_rem, child.wait()).await.is_err() {
                        tokio::spawn(async move {
                            let _ = child.start_kill();
                            let _ = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
                        });
                    }
                    Err(anyhow!(
                        "WDDM VRAM guard: `magnitude models stop` excedeu 6s e foi encerrado — abortado fail-closed para evitar sobreposição de VRAM."
                    ))
                }
            }
        }
    }

    pub(crate) async fn try_start_magnitude_at(&self, base: &str) -> bool {
        let clean = base.trim_end_matches('/');
        // Enforce a single strict 30s wall-clock budget across initial probe, spawn, and readiness loop!
        let startup_deadline = Instant::now() + Duration::from_secs(30);
        let init_rem = startup_deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(init_rem, self.probe_magnitude_health(clean)).await {
            Ok(MagnitudeHealthProbe::Ready) => return true,
            Ok(MagnitudeHealthProbe::Error) | Err(_) => return false,
            Ok(MagnitudeHealthProbe::ConfirmedOffline) => {
                // Codex R25 P2 #7 + R26 P2 #4: Confirmed service loss — invalidate warm residency
                // within the remaining startup deadline (capped at 2s) so startup never overshoots 30s!
                let inv_budget = startup_deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_secs(2));
                if !inv_budget.is_zero() {
                    self.invalidate_magnitude_residency_bounded(None, inv_budget).await;
                }
            }
        }
        let origin_eligible = Self::is_default_magnitude_origin(clean) || {
            #[cfg(test)]
            {
                self.test_force_default_magnitude_spawn_eligible
            }
            #[cfg(not(test))]
            {
                false
            }
        };
        if !origin_eligible {
            return false;
        }
        #[cfg(test)]
        {
            self.magnitude_spawn_attempts.fetch_add(1, Ordering::SeqCst);
            if self.test_force_default_magnitude_spawn_eligible {
                return false;
            }
        }
        let Some(bin) = Self::find_magnitude_bin() else {
            return false;
        };
        let mut cmd = std::process::Command::new(&bin);
        cmd.arg("serve")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000 | 0x00000008); // CREATE_NO_WINDOW | DETACHED_PROCESS
        }
        if cmd.spawn().is_err() {
            return false;
        }
        // Cold first boot on Windows CUDA takes ~14s (returns 503 while starting).
        // Bound every readiness probe by the remaining wall-clock budget so total wait never overshoots 30s!
        while Instant::now() < startup_deadline {
            let sleep_for = Duration::from_millis(500)
                .min(startup_deadline.saturating_duration_since(Instant::now()));
            if sleep_for.is_zero() {
                break;
            }
            tokio::time::sleep(sleep_for).await;
            let probe_rem = startup_deadline.saturating_duration_since(Instant::now());
            if probe_rem.is_zero() {
                break;
            }
            if matches!(
                tokio::time::timeout(probe_rem, self.probe_magnitude_health(clean)).await,
                Ok(MagnitudeHealthProbe::Ready)
            ) {
                return true;
            }
        }
        false
    }

    /// F-M06: Auto-starts local default Ollama ONLY on confirmed TCP refusal (`ConfirmedOffline`),
    /// reusing the typed `detect_ollama_models_probe` (NEVER spawning `ollama serve` on HTTP 401/500
    /// or malformed JSON!) and explicitly binding `OLLAMA_HOST`!
    async fn try_start_ollama(&self) -> bool {
        let _start_guard = self.start_lock.lock().await;
        self.try_start_ollama_at("http://127.0.0.1:11434").await
    }

    pub(crate) async fn try_start_ollama_at(&self, ollama_base: &str) -> bool {
        let base = ollama_base.trim_end_matches('/');
        let startup_deadline = Instant::now() + Duration::from_secs(15);
        let init_rem = startup_deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(init_rem, crate::setup::detect_ollama_models_probe(base)).await {
            Ok(crate::setup::OllamaTagsProbe::Ready(_)) => return true,
            Ok(crate::setup::OllamaTagsProbe::Error(_)) | Err(_) => return false,
            Ok(crate::setup::OllamaTagsProbe::ConfirmedOffline) => {}
        }
        let origin_eligible = crate::setup::is_default_ollama_installation_origin(base) || {
            #[cfg(test)]
            {
                self.test_force_default_ollama_spawn_eligible
            }
            #[cfg(not(test))]
            {
                false
            }
        };
        if !origin_eligible {
            return false;
        }
        #[cfg(test)]
        {
            self.ollama_spawn_attempts.fetch_add(1, Ordering::SeqCst);
            if self.test_force_default_ollama_spawn_eligible {
                return false;
            }
        }

        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut candidates: Vec<String> = vec!["ollama".to_string()];
        #[cfg(windows)]
        if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
            let p = std::path::PathBuf::from(local_app)
                .join("Programs")
                .join("Ollama")
                .join("ollama.exe");
            if p.is_file() {
                candidates.insert(0, p.to_string_lossy().to_string());
            }
        }

        let ollama_models_dir = resolve_ollama_models_dir();
        let mut spawned = false;
        for bin in candidates {
            let mut cmd = std::process::Command::new(&bin);
            cmd.env("OLLAMA_HOST", base)
                .arg("serve")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if let Some(ref models_dir) = ollama_models_dir {
                cmd.env("OLLAMA_MODELS", models_dir);
            }
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x08000000 | 0x00000008); // CREATE_NO_WINDOW | DETACHED_PROCESS
            }
            if cmd.spawn().is_ok() {
                spawned = true;
                break;
            }
        }
        if !spawned {
            return false;
        }

        while Instant::now() < startup_deadline {
            let sleep_for = Duration::from_millis(500)
                .min(startup_deadline.saturating_duration_since(Instant::now()));
            if sleep_for.is_zero() {
                break;
            }
            tokio::time::sleep(sleep_for).await;
            let probe_rem = startup_deadline.saturating_duration_since(Instant::now());
            if probe_rem.is_zero() {
                break;
            }
            if matches!(
                tokio::time::timeout(probe_rem, crate::setup::detect_ollama_models_probe(base)).await,
                Ok(crate::setup::OllamaTagsProbe::Ready(_))
            ) {
                return true;
            }
        }
        false
    }

    /// Resolves an active (endpoint, model) — auto-starting Ollama on :11434 or managed llama-server on demand.
    #[allow(dead_code)]
    pub async fn ensure_ready(&self, cfg: &LocalEngineConfig) -> Result<(String, String)> {
        self.ensure_ready_scoped(cfg, false, false).await
    }

    fn effective_vram_mb(&self) -> Option<u64> {
        self.vram_override_mb
            .or_else(|| crate::config::detect_hardware().gpu.map(|g| g.vram_total_mb))
    }

    /// M8 + H5 + F-H03 + F-M07: Collects EVERY relevant local Ollama native API base (using
    /// idempotent `canonicalize_native_ollama_base` on already-resolved bases and single-strip
    /// `ollama_native_api_base_from_endpoint` on config endpoints!) INCLUDING `unresolved_ollama_origins`!
    fn ollama_bases_for_eviction(
        &self,
        cfg: &LocalEngineConfig,
        residency_w: &ResidencyState,
    ) -> Vec<String> {
        let mut bases: Vec<String> = Vec::new();
        let mut push_native_base = |raw_native: &str| {
            let norm = LocalEngineConfig::canonicalize_native_ollama_base(raw_native)
                .unwrap_or_else(|| raw_native.trim().trim_end_matches('/').to_string());
            if !norm.is_empty() && Self::is_loopback_endpoint(&norm) && !bases.contains(&norm) {
                bases.push(norm);
            }
        };
        if let Some(ref ov) = self.ollama_base_override {
            push_native_base(ov);
        }
        // Deterministic sorted order across tracked owned, external, AND unresolved origins (`M8` + `F-M07`)!
        let mut tracked: Vec<&str> = residency_w
            .owned_ollama_models
            .iter()
            .map(|(o, _)| o.as_str())
            .chain(
                residency_w
                    .externally_owned_ollama_models
                    .iter()
                    .map(|(o, _)| o.as_str()),
            )
            .chain(residency_w.unresolved_ollama_origins.iter().map(String::as_str))
            .collect();
        tracked.sort_unstable();
        tracked.dedup();
        for o in tracked {
            push_native_base(o);
        }
        if let Some(ref last) = residency_w.last_known_ollama_origin {
            push_native_base(last);
        }
        // H-07: Never silently contact the real production `127.0.0.1:11434` daemon during unit/integration tests!
        if cfg!(test) {
            return bases;
        }
        let check_cfg_ep = |le: &LocalEngineConfig| -> Option<String> {
            let is_ollama_cfg = LocalEngineConfig::is_ollama_endpoint(&le.endpoint)
                || (le
                    .primary_backend
                    .as_deref()
                    .map(|b| b.eq_ignore_ascii_case("ollama"))
                    .unwrap_or(false)
                    && !LocalEngineConfig::is_magnitude_endpoint(&le.endpoint)
                    && !LocalEngineConfig::is_lm_studio_endpoint(&le.endpoint)
                    && !LocalEngineConfig::is_llama_server_endpoint(&le.endpoint));
            if is_ollama_cfg {
                LocalEngineConfig::ollama_native_api_base_from_endpoint(&le.endpoint)
            } else {
                None
            }
        };
        if let Some(b) = check_cfg_ep(cfg) {
            push_native_base(&b);
        }
        let coder_le = cfg.for_coder_role();
        if let Some(b) = check_cfg_ep(&coder_le) {
            push_native_base(&b);
        }
        if self.ollama_base_override.is_none() {
            push_native_base("http://127.0.0.1:11434");
        }
        bases
    }

    /// Codex R27 P2 #7: Fetches live resident Ollama model names from `/api/ps` ONCE (bounded 1.2s)
    /// so fallback candidate selection never issues N sequential `/api/ps` HTTP requests!
    pub async fn live_ollama_resident_models(&self, ollama_base: &str) -> Vec<String> {
        match self.probe_ollama_inventory(ollama_base).await {
            OllamaInventoryProbe::Ready(models) => models,
            _ => Vec::new(),
        }
    }

    pub fn ollama_model_matches_name(a: &str, b: &str) -> bool {
        ollama_model_matches(a, b)
    }

    /// M-02 + C2-M02 + C2-H04: Bounded, no-redirect, no-proxy `/api/ps` probe that explicitly
    /// distinguishes `Offline` vs `Ready` vs `Malformed` vs `Error` (NEVER converting malformed JSON
    /// or missing `"models"` into an empty resident list!).
    async fn probe_ollama_inventory(&self, ollama_base: &str) -> OllamaInventoryProbe {
        let base = ollama_base.trim_end_matches('/');
        let client = Client::builder()
            // Windows loopback SYN retries ~2.05s before returning WSAECONNREFUSED; give connect
            // 2.5s so an offline Ollama cleanly resolves as `Offline` instead of a 1.2s timeout error.
            .connect_timeout(Duration::from_millis(2500))
            .timeout(Duration::from_millis(3000))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap_or_else(|_| self.loopback_client.clone());
        let resp = match client.get(format!("{base}/api/ps")).send().await {
            Ok(r) => r,
            Err(e) => {
                if e.is_connect() {
                    return OllamaInventoryProbe::Offline;
                }
                return OllamaInventoryProbe::Error(format!("Ollama /api/ps falhou: {e}"));
            }
        };
        if !resp.status().is_success() {
            return OllamaInventoryProbe::Error(format!(
                "Ollama /api/ps retornou HTTP {}",
                resp.status()
            ));
        }
        let bytes = match read_response_bytes_bounded(resp, 512 * 1024).await {
            Ok(b) => b,
            Err(e) => return OllamaInventoryProbe::Error(e.to_string()),
        };
        let body: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(e) => return OllamaInventoryProbe::Malformed(format!("JSON inválido em /api/ps: {e}")),
        };
        let Some(arr) = body.as_object().and_then(|o| o.get("models")).and_then(|m| m.as_array()) else {
            return OllamaInventoryProbe::Malformed(
                "Resposta /api/ps sem array obrigatório `models`.".to_string(),
            );
        };
        if arr.len() > 128 {
            return OllamaInventoryProbe::Malformed("Resposta /api/ps excede 128 modelos.".to_string());
        }
        let mut loaded = Vec::with_capacity(arr.len());
        for item in arr {
            let Some(obj) = item.as_object() else {
                return OllamaInventoryProbe::Malformed("Entrada não-objeto em /api/ps.models".to_string());
            };
            let Some(name) = obj
                .get("name")
                .or_else(|| obj.get("model"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= 256)
            else {
                return OllamaInventoryProbe::Malformed(
                    "Entrada sem `name`/`model` válido em /api/ps.models".to_string(),
                );
            };
            loaded.push(name.to_string());
        }
        OllamaInventoryProbe::Ready(loaded)
    }

    /// F-H04 + C10-M05: Live `/api/ps` residency & ownership reconciliation executed AFTER acquiring
    /// the final execution & IPC lock so:
    /// 1. A stale 5-second cache NEVER bypasses cold-load RAM admission (`F-H04`), AND
    /// 2. If an external client loaded `model` between an earlier `ConfirmedAbsent` check and the
    ///    post-lock probe, ownership transitions conservatively to `ConfirmedExternal` so Equinox
    ///    NEVER claims or unloads another client's model (`C10-M05`)!
    async fn reconcile_post_lock_ollama_residency(
        &self,
        ollama_base: &str,
        model: &str,
        initial_preload_state: PreloadCheckState,
    ) -> (bool, PreloadCheckState) {
        let trimmed = model.trim();
        if trimmed.is_empty() {
            return (false, PreloadCheckState::Unknown);
        }
        match self.probe_ollama_inventory(ollama_base).await {
            OllamaInventoryProbe::Ready(resident) => {
                let is_resident = resident
                    .iter()
                    .any(|rm| ollama_model_matches(rm, trimmed));
                if is_resident {
                    let reconciled = if initial_preload_state == PreloadCheckState::AlreadyOwned {
                        PreloadCheckState::AlreadyOwned
                    } else {
                        // C10-M05: Newly observed resident model was NOT loaded by Equinox!
                        PreloadCheckState::ConfirmedExternal
                    };
                    (true, reconciled)
                } else {
                    (false, PreloadCheckState::ConfirmedAbsent)
                }
            }
            OllamaInventoryProbe::Offline
            | OllamaInventoryProbe::Malformed(_)
            | OllamaInventoryProbe::Error(_) => (false, PreloadCheckState::Unknown),
        }
    }

    /// P1 + H-04 + C2-H04 + F-M07 WDDM Mutual VRAM Exclusion:
    /// - Fails CLOSED on `/api/ps` errors or malformed payloads!
    /// - When `require_verified_empty` is `true` (origin was previously owned/unresolved!), an
    ///   unreachable/`Offline` gateway ALSO fails CLOSED instead of silently clearing unresolved state!
    /// - Evicts ONLY models verified as Equinox-owned on `(origin, model)`!
    /// - Refuses to kill externally-owned Ollama models!
    /// - Fails CLOSED if the mandatory post-eviction verification probe fails, returns malformed JSON,
    ///   or shows any model still resident!
    async fn evict_ollama_models_at(
        &self,
        ollama_base: &str,
        owned_for_origin: &std::collections::HashSet<String>,
        require_verified_empty: bool,
    ) -> Result<usize> {
        let base = ollama_base.trim_end_matches('/');
        let loaded = match self.probe_ollama_inventory(base).await {
            OllamaInventoryProbe::Offline if require_verified_empty => {
                return Err(anyhow!(
                    "WDDM VRAM guard (fail-closed): origem Ollama previamente ativa/pendente ({base}) ficou inacessível sem confirmação de descarregamento em /api/ps — reconcilie antes de prosseguir."
                ));
            }
            OllamaInventoryProbe::Offline => return Ok(0),
            OllamaInventoryProbe::Ready(v) => v,
            OllamaInventoryProbe::Malformed(e) | OllamaInventoryProbe::Error(e) => {
                return Err(anyhow!(
                    "WDDM VRAM guard (fail-closed): não foi possível verificar modelos residentes em {base}/api/ps ({e})."
                ));
            }
        };
        if loaded.is_empty() {
            return Ok(0);
        }

        let mut to_evict = Vec::new();
        let mut external_models = Vec::new();
        for model_name in loaded {
            let is_owned = owned_for_origin
                .iter()
                .any(|owned| ollama_model_matches(&model_name, owned));
            if is_owned {
                to_evict.push(model_name);
            } else {
                external_models.push(model_name);
            }
        }

        if !external_models.is_empty() {
            return Err(anyhow!(
                "WDDM VRAM guard bloqueou Magnitude: modelo(s) externo(s) no Ollama [{}] pertencem a outro processo em GPU <=16 GB. Descarregue-o manualmente (`ollama stop`) para evitar PCIe thrashing.",
                external_models.join(", ")
            ));
        }

        let client = Client::builder()
            .timeout(Duration::from_millis(2000))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap_or_else(|_| self.loopback_client.clone());

        let mut evicted = 0usize;
        let mut failed = Vec::new();
        for model_name in &to_evict {
            let res = client
                .post(format!("{base}/api/generate"))
                .json(&json!({ "model": model_name, "keep_alive": 0 }))
                .send()
                .await;
            if res.map(|r| r.status().is_success()).unwrap_or(false) {
                evicted += 1;
            } else {
                failed.push(model_name.clone());
            }
        }

        if !failed.is_empty() {
            return Err(anyhow!(
                "WDDM VRAM guard falhou ao descarregar modelo(s) Ollama [{}] em {base} antes de acionar Magnitude.",
                failed.join(", ")
            ));
        }

        // C2-H04 + H-04: Mandatory fail-closed post-eviction verification via `/api/ps` (even `Offline` fails closed!).
        if evicted > 0 {
            match self.probe_ollama_inventory(base).await {
                OllamaInventoryProbe::Ready(still_loaded) => {
                    if !still_loaded.is_empty() {
                        return Err(anyhow!(
                            "WDDM VRAM guard: modelo(s) Ollama [{}] permaneceram residentes após keep_alive=0 em {base}.",
                            still_loaded.join(", ")
                        ));
                    }
                }
                OllamaInventoryProbe::Offline => {
                    return Err(anyhow!(
                        "WDDM VRAM guard (fail-closed): Ollama ficou indisponível em {base}/api/ps durante a confirmação de despejo."
                    ));
                }
                OllamaInventoryProbe::Malformed(e) | OllamaInventoryProbe::Error(e) => {
                    return Err(anyhow!(
                        "WDDM VRAM guard (fail-closed): falha ao confirmar despejo de VRAM em {base}/api/ps ({e})."
                    ));
                }
            }
        }
        Ok(evicted)
    }

    /// C2-H03: Public entry point for Arena warmup/inference to participate in the exact same GPU
    /// residency coordinator as workers, compression, shadow reviews, and AutoResearch!
    pub async fn acquire_external_ollama_guard(
        &self,
        ollama_base: &str,
        model: &str,
    ) -> Result<ExternalGpuGuard<'_>> {
        let mut fake_cfg = LocalEngineConfig {
            mode: "auto".into(),
            endpoint: format!("{}/v1", ollama_base.trim_end_matches('/')),
            model: model.to_string(),
            primary_backend: Some("ollama".into()),
            coder_model: None,
            coder_endpoint: None,
            coder_backend: None,
            api_key: None,
            coder_api_key: None,
            idle_unload_secs: 600,
            llama_server_bin: None,
            model_path: None,
            ple_path: None,
            ctx_size: 8192,
            gpu_layers: -1,
            kv_cache_type: "q8_0".into(),
            spec_mtp: false,
            lazy_mode: "auto".into(),
            extra_args: vec![],
            config_revision: 0,
            disable_bundled_magnitude: false,
        };
        fake_cfg.endpoint = crate::config::EquinoxConfig::normalize_local_endpoint(&fake_cfg.endpoint, "auto");
        // H-05: Enforce spill-aware cold-load RAM admission preserving configured `min_free_ram_mb`!
        let resident_now = self.is_model_resident(&fake_cfg).await;
        self.check_cold_load_ram_admission_for(
            &fake_cfg,
            &fake_cfg.endpoint,
            model,
            false,
            resident_now,
            None,
            "carregar modelo na Arena",
        )?;
        let (guard, ipc, preload_state_raw, ownership_epoch) = self
            .acquire_gpu_residency_guard(&fake_cfg, &fake_cfg.endpoint, ActiveGpuLane::Ollama, model)
            .await?;
        // F-H04 + C10-M05 + C11-M06 + Codex R30 P1 #3: Re-probe LIVE `/api/ps` residency AFTER
        // acquiring the final execution & IPC lock. If cached `AlreadyOwned` is contradicted BEFORE
        // inference, durably purge stale ownership from memory + IPC NOW before returning the guard!
        let (mut guard, mut ipc, mut preload_state_raw, mut ownership_epoch) = (
            guard,
            ipc,
            preload_state_raw,
            ownership_epoch,
        );
        let (mut resident_post_guard, mut preload_state) = self
            .reconcile_post_lock_ollama_residency(ollama_base, model, preload_state_raw)
            .await;
        if preload_state_raw == PreloadCheckState::AlreadyOwned
            && matches!(
                preload_state,
                PreloadCheckState::ConfirmedAbsent | PreloadCheckState::ConfirmedExternal
            )
        {
            drop(ipc);
            drop(guard);
            let _ = self
                .reconcile_ollama_post_lock_observation(
                    ollama_base,
                    model,
                    preload_state_raw,
                    preload_state,
                    ownership_epoch,
                )
                .await?;
            let re = self
                .acquire_gpu_residency_guard(&fake_cfg, &fake_cfg.endpoint, ActiveGpuLane::Ollama, model)
                .await?;
            guard = re.0;
            ipc = re.1;
            preload_state_raw = re.2;
            ownership_epoch = re.3;
            let rec = self
                .reconcile_post_lock_ollama_residency(ollama_base, model, preload_state_raw)
                .await;
            resident_post_guard = rec.0;
            preload_state = rec.1;
        }
        if let Err(e) = self.check_cold_load_ram_admission_for(
            &fake_cfg,
            &fake_cfg.endpoint,
            model,
            false,
            resident_post_guard,
            None,
            "carregar modelo na Arena",
        ) {
            drop(ipc);
            drop(guard);
            let _ = self
                .reconcile_ollama_post_lock_observation(
                    ollama_base,
                    model,
                    preload_state_raw,
                    preload_state,
                    ownership_epoch,
                )
                .await;
            return Err(e);
        }
        Ok(ExternalGpuGuard {
            _guard: guard,
            _ipc: ipc,
            preload_state,
            ownership_epoch,
        })
    }

    /// C11-M06 + C12-M06 + Codex R30 P2 #8: Invalidates obsolete owned/external Ollama evidence
    /// when a post-lock `/api/ps` probe positively observed absence (`ConfirmedAbsent`) or an
    /// external takeover (`ConfirmedExternal`), durably persisting removed ownership into IPC and
    /// propagating persistence errors (marking `retained_origins_unpersisted = true` on failure)!
    pub async fn reconcile_ollama_post_lock_observation(
        &self,
        ollama_base: &str,
        model: &str,
        initial_state: PreloadCheckState,
        observed_state: PreloadCheckState,
        expected_epoch: u64,
    ) -> Result<u64> {
        if model.trim().is_empty() {
            return Ok(expected_epoch);
        }
        let origin_key = LocalEngineConfig::canonicalize_native_ollama_base(ollama_base)
            .unwrap_or_else(|| ollama_base.trim_end_matches('/').to_string());
        let model_key = model.trim().to_ascii_lowercase();
        if observed_state == PreloadCheckState::ConfirmedAbsent {
            let mut w = self.residency_lock.write().await;
            let mut ipc_excl = match CrossProcessGpuLock::acquire(self.ipc_lock_path.clone(), true).await {
                Ok(lk) => lk,
                Err(e) => {
                    w.retained_origins_unpersisted = true;
                    return Err(e);
                }
            };
            if let Some(ref lk) = ipc_excl {
                sync_residency_from_authoritative_ipc(&mut w, lk);
            }
            // Codex R36 P1 #1: Re-anchor any retained Ollama/Magnitude origins discovered across
            // IPC loss/rollback BEFORE returning on epoch mismatch or releasing the exclusive lock!
            if let Err(e) =
                Self::reanchor_retained_magnitude_origin_if_ipc_lost(&mut w, ipc_excl.as_mut())
            {
                w.retained_origins_unpersisted = true;
                return Err(e);
            }
            if w.ownership_epoch != expected_epoch {
                return Ok(expected_epoch);
            }
            let prev_owned = w.owned_ollama_models.len();
            let prev_ext = w.externally_owned_ollama_models.len();
            w.owned_ollama_models
                .retain(|(o, m)| !(o == &origin_key && ollama_model_matches(m, &model_key)));
            w.externally_owned_ollama_models
                .retain(|(o, m)| !(o == &origin_key && ollama_model_matches(m, &model_key)));
            if w.owned_ollama_models.len() != prev_owned
                || w.externally_owned_ollama_models.len() != prev_ext
            {
                w.ownership_epoch = w.ownership_epoch.wrapping_add(1);
            }
            if w.owned_ollama_models.len() != prev_owned {
                if let Some(ref mut lk) = ipc_excl {
                    lk.set_owned_ollama_models(&w.owned_ollama_models);
                    if let Err(e) = lk.persist_current_state() {
                        w.retained_origins_unpersisted = true;
                        return Err(e);
                    }
                    commit_ipc_sync(&mut w, lk);
                }
            }
            return Ok(w.ownership_epoch);
        } else if observed_state == PreloadCheckState::ConfirmedExternal
            && initial_state != PreloadCheckState::ConfirmedExternal
        {
            let mut w = self.residency_lock.write().await;
            let mut ipc_excl = match CrossProcessGpuLock::acquire(self.ipc_lock_path.clone(), true).await {
                Ok(lk) => lk,
                Err(e) => {
                    w.retained_origins_unpersisted = true;
                    return Err(e);
                }
            };
            if let Some(ref lk) = ipc_excl {
                sync_residency_from_authoritative_ipc(&mut w, lk);
            }
            // Codex R36 P1 #1: Re-anchor any retained Ollama/Magnitude origins discovered across
            // IPC loss/rollback BEFORE returning on epoch mismatch or releasing the exclusive lock!
            if let Err(e) =
                Self::reanchor_retained_magnitude_origin_if_ipc_lost(&mut w, ipc_excl.as_mut())
            {
                w.retained_origins_unpersisted = true;
                return Err(e);
            }
            if w.ownership_epoch != expected_epoch {
                return Ok(expected_epoch);
            }
            let prev_owned = w.owned_ollama_models.len();
            w.owned_ollama_models
                .retain(|(o, m)| !(o == &origin_key && ollama_model_matches(m, &model_key)));
            w.externally_owned_ollama_models
                .insert((origin_key, model_key));
            if w.owned_ollama_models.len() != prev_owned {
                w.ownership_epoch = w.ownership_epoch.wrapping_add(1);
                if let Some(ref mut lk) = ipc_excl {
                    lk.set_owned_ollama_models(&w.owned_ollama_models);
                    if let Err(e) = lk.persist_current_state() {
                        w.retained_origins_unpersisted = true;
                        return Err(e);
                    }
                    commit_ipc_sync(&mut w, lk);
                }
            }
            return Ok(w.ownership_epoch);
        }
        Ok(expected_epoch)
    }

    /// H-04 + F-H03 + F-M07 + C10-M04 + C10-M05 + C11-M05 + C11-M06: Records verified Equinox
    /// ownership of an Ollama model ONLY AFTER inference succeeds, final post-lock inspection
    /// CONFIRMED absence, AND `ownership_epoch` matches. Reconciles BOTH `ConfirmedAbsent -> External`
    /// AND the inverse `ConfirmedExternal -> ConfirmedAbsent -> Equinox load`, adopts authoritative
    /// IPC removals without resurrecting cleared origins, and propagates IPC persistence errors!
    pub async fn record_ollama_load_succeeded(
        &self,
        ollama_base: &str,
        model: &str,
        preload_state: PreloadCheckState,
        expected_epoch: u64,
    ) -> Result<()> {
        if model.trim().is_empty() {
            return Ok(());
        }
        let origin_key = LocalEngineConfig::canonicalize_native_ollama_base(ollama_base)
            .unwrap_or_else(|| ollama_base.trim_end_matches('/').to_string());
        let model_key = model.trim().to_ascii_lowercase();
        let mut w = self.residency_lock.write().await;
        let mut ipc_excl = CrossProcessGpuLock::acquire(self.ipc_lock_path.clone(), true).await?;
        if let Some(ref lk) = ipc_excl {
            sync_residency_from_authoritative_ipc(&mut w, lk);
        }
        // Codex R36 P1 #1: Re-anchor any retained Ollama/Magnitude origins discovered across IPC
        // loss/rollback BEFORE returning on epoch mismatch or releasing the exclusive lock!
        Self::reanchor_retained_magnitude_origin_if_ipc_lost(&mut w, ipc_excl.as_mut())?;
        if w.ownership_epoch != expected_epoch {
            return Ok(());
        }
        if preload_state == PreloadCheckState::ConfirmedExternal {
            let prev_owned = w.owned_ollama_models.len();
            w.owned_ollama_models
                .retain(|(o, m)| !(o == &origin_key && ollama_model_matches(m, &model_key)));
            w.externally_owned_ollama_models
                .insert((origin_key, model_key));
            if w.owned_ollama_models.len() != prev_owned {
                if let Some(ref mut lk) = ipc_excl {
                    lk.set_owned_ollama_models(&w.owned_ollama_models);
                    lk.persist_current_state()?;
                    commit_ipc_sync(&mut w, lk);
                }
            }
            return Ok(());
        }
        if preload_state != PreloadCheckState::ConfirmedAbsent {
            return Ok(());
        }
        // C11-M06: Post-lock `/api/ps` positively confirmed absence BEFORE Equinox loaded the model,
        // so any obsolete external-ownership entry for `(origin_key, model_key)` MUST be cleared!
        w.externally_owned_ollama_models
            .retain(|(o, m)| !(o == &origin_key && ollama_model_matches(m, &model_key)));
        w.unresolved_ollama_origins.insert(origin_key.clone());
        w.owned_ollama_models.insert((origin_key, model_key));
        if let Some(ref mut lk) = ipc_excl {
            lk.set_unresolved_ollama_origins(&w.unresolved_ollama_origins);
            lk.set_owned_ollama_models(&w.owned_ollama_models);
            lk.persist_current_state()?;
            commit_ipc_sync(&mut w, lk);
        }
        Ok(())
    }

    /// H-03 + H-04 + C2-H03 + C2-H04: Acquires a GPU residency read guard for `target_lane`,
    /// validating cross-process persisted lane & managed PID state on BOTH fast and transition paths
    /// and returning `(guard, ipc, preload_state, ownership_epoch)`!
    async fn acquire_gpu_residency_guard(
        &self,
        cfg: &LocalEngineConfig,
        resolved_endpoint: &str,
        target_lane: ActiveGpuLane,
        active_model: &str,
    ) -> Result<(
        tokio::sync::RwLockReadGuard<'_, ResidencyState>,
        Option<CrossProcessGpuLock>,
        PreloadCheckState,
        u64,
    )> {
        let (g, ipc, p, ep, _) = self
            .acquire_gpu_residency_guard_inner(
                cfg,
                resolved_endpoint,
                target_lane,
                active_model,
                false,
            )
            .await?;
        Ok((g, ipc, p, ep))
    }

    async fn acquire_gpu_residency_guard_inner(
        &self,
        cfg: &LocalEngineConfig,
        resolved_endpoint: &str,
        target_lane: ActiveGpuLane,
        active_model: &str,
        enforce_magnitude_ram_admission: bool,
    ) -> Result<(
        tokio::sync::RwLockReadGuard<'_, ResidencyState>,
        Option<CrossProcessGpuLock>,
        PreloadCheckState,
        u64,
        bool,
    )> {
        let vram_mb = self.effective_vram_mb();
        let needs_mutual_exclusion = vram_mb.map(|v| v <= 17_408).unwrap_or(true);
        let ollama_origin_now = if target_lane == ActiveGpuLane::Ollama {
            LocalEngineConfig::ollama_native_api_base_from_endpoint(resolved_endpoint)
        } else {
            None
        };
        let model_key = active_model.trim().to_ascii_lowercase();

        // Fast read path: lane matches in-process AND matches cross-process IPC file lane!
        {
            let r = self.residency_lock.read().await;
            let recency_ok = r
                .last_reconciled_at
                .map(|t| t.elapsed() < Duration::from_secs(5))
                .unwrap_or(false);
            let ollama_state_known = if let Some(ref ok) = ollama_origin_now {
                r.last_known_ollama_origin.as_deref() == Some(ok.as_str())
                    && recency_ok
                    && (r.owned_ollama_models.iter().any(|(o, m)| o == ok && ollama_model_matches(m, &model_key))
                        || r.externally_owned_ollama_models.iter().any(|(o, m)| o == ok && ollama_model_matches(m, &model_key)))
            } else {
                true
            };
            // R23/R25 + Codex R29 P1 #2 + R31 P1 #3 + P2 #10:
            // Require POSITIVE equality on BOTH Magnitude model AND canonical origin in BOTH local
            // state AND IPC on the fast path — unknown/unconfirmed or mismatched model/origin MUST
            // go through exclusive reconciliation!
            let needs_exclusive_origin_clear = needs_mutual_exclusion
                && matches!(target_lane, ActiveGpuLane::Magnitude | ActiveGpuLane::Other);
            let mag_origin_now_fast = (target_lane == ActiveGpuLane::Magnitude)
                .then(|| Self::magnitude_origin_from_endpoint(resolved_endpoint))
                .flatten();
            let mag_model_same = target_lane != ActiveGpuLane::Magnitude
                || (!model_key.is_empty()
                    && r.last_magnitude_model
                        .as_deref()
                        .is_some_and(|prev| prev.eq_ignore_ascii_case(&model_key)));
            let mag_origin_same = target_lane != ActiveGpuLane::Magnitude
                || (mag_origin_now_fast.is_some()
                    && r.last_magnitude_origin.as_deref() == mag_origin_now_fast.as_deref());
            let mag_fast_ok = (target_lane != ActiveGpuLane::Magnitude
                || (recency_ok && mag_model_same && mag_origin_same))
                && (target_lane == ActiveGpuLane::Magnitude || r.last_magnitude_origin.is_none())
                && r.unresolved_magnitude_origins.is_empty()
                && !r.retained_magnitude_origin_unpersisted
                && !r.retained_managed_owner_unpersisted
                && (!needs_mutual_exclusion
                    || target_lane == ActiveGpuLane::ManagedLlama
                    || (r.last_observed_managed_pid.is_none()
                        && r.last_observed_startup_pending_owner_pid.is_none()))
                && (!needs_exclusive_origin_clear
                    || (r.unresolved_ollama_origins.is_empty() && !r.retained_origins_unpersisted));
            // R18: Enforce symmetric lane equality unconditionally on fast path, matching reacquisition.
            let compatible = r.active_lane == target_lane && ollama_state_known && mag_fast_ok;
            if compatible {
                let ipc_shared = CrossProcessGpuLock::acquire(self.ipc_lock_path.clone(), false).await?;
                let ipc_lane_ok = match &ipc_shared {
                    Some(lk) => {
                        let ipc_mag_identity_ok = target_lane != ActiveGpuLane::Magnitude
                            || (lk.observed_last_magnitude_origin.as_deref()
                                == mag_origin_now_fast.as_deref()
                                && lk
                                    .observed_last_magnitude_model
                                    .as_deref()
                                    .is_some_and(|prev| prev.eq_ignore_ascii_case(&model_key)));
                        lk.observed_lane == target_lane
                            && ipc_mag_identity_ok
                            && lk.observed_unresolved_magnitude_origins.is_empty()
                            && (!needs_exclusive_origin_clear
                                || lk.observed_unresolved_ollama_origins.is_empty())
                            && (!needs_mutual_exclusion
                                || target_lane == ActiveGpuLane::ManagedLlama
                                || (lk.observed_managed_pid.is_none()
                                    && lk.observed_startup_pending_owner_pid.is_none()))
                    }
                    None => true,
                };
                // C12-M04 + R14: Any IPC state revision written by another process OR deleted state file
                // MUST force slow-path authoritative reconciliation so stale Magnitude/Ollama state never survives!
                let ipc_rev_synced = match &ipc_shared {
                    Some(lk) => {
                        if lk.observed_has_state_file {
                            lk.observed_state_revision == r.last_synced_ipc_revision
                                && lk.observed_state_nonce.is_some()
                                && lk.observed_state_nonce == r.last_synced_ipc_nonce
                                && lk.observed_state_chain_id.is_some()
                                && lk.observed_state_chain_id == r.last_synced_ipc_chain_id
                        } else {
                            !r.has_synced_ipc
                                && r.last_synced_ipc_nonce.is_none()
                                && r.last_synced_ipc_chain_id.is_none()
                                && !r.magnitude_confirmed_resident
                        }
                    }
                    None => true,
                };
                // R26: Also verify no in-process managed child is live on non-ManagedLlama lanes
                // (lock order matches slow path: residency_lock -> inner).
                let local_managed_ok = !needs_mutual_exclusion
                    || target_lane == ActiveGpuLane::ManagedLlama
                    || self.inner.read().await.managed.is_none();
                if ipc_lane_ok && ipc_rev_synced && local_managed_ok {
                    let preload_state = if let Some(ref ok) = ollama_origin_now {
                        if r.externally_owned_ollama_models
                            .iter()
                            .any(|(o, m)| o == ok && ollama_model_matches(m, &model_key))
                        {
                            PreloadCheckState::ConfirmedExternal
                        } else if r
                            .owned_ollama_models
                            .iter()
                            .any(|(o, m)| o == ok && ollama_model_matches(m, &model_key))
                        {
                            // H-04: Distinguish already-owned resident model from freshly confirmed-absent!
                            PreloadCheckState::AlreadyOwned
                        } else {
                            PreloadCheckState::Unknown
                        }
                    } else {
                        PreloadCheckState::Unknown
                    };
                    let epoch = r.ownership_epoch;
                    return Ok((r, ipc_shared, preload_state, epoch, false));
                }
            }
        }

        // Slow transition / reconciliation path with atomic cross-process lane re-verification loop (`H-03`):
        for _attempt in 0..8 {
            let mut w = self.residency_lock.write().await;
            let mut ipc_excl = CrossProcessGpuLock::acquire(self.ipc_lock_path.clone(), true).await?;
            let ipc_sync_diverged = ipc_excl
                .as_ref()
                .map(|lk| sync_residency_from_authoritative_ipc(&mut w, lk))
                .unwrap_or(false);
            // Codex R33 P1 #2: Immediately re-anchor any retained local Magnitude origin into IPC
            // if the IPC state file disappeared, BEFORE any Ollama/managed reconciliation can write
            // an intermediate `lane = None` record on error!
            Self::reanchor_retained_magnitude_origin_if_ipc_lost(&mut w, ipc_excl.as_mut())?;
            let ipc_lane_before = ipc_excl
                .as_ref()
                .map(|lk| lk.observed_lane)
                .unwrap_or(w.active_lane);
            // R19: IPC divergence invalidation is centralized in `sync_residency_from_authoritative_ipc`;
            // keep only the in-process fallback when no IPC lockfile is configured (`ipc_excl.is_none()`).
            if ipc_excl.is_none()
                && ipc_lane_before != ActiveGpuLane::Magnitude
                && (w.active_lane == ActiveGpuLane::Magnitude
                    || w.magnitude_confirmed_resident
                    || w.last_magnitude_model.is_some()
                    || w.last_magnitude_pending_model.is_some()
                    || w.last_magnitude_confirmed_at.is_some())
            {
                let should_bump_epoch =
                    w.magnitude_confirmed_resident || w.active_lane == ActiveGpuLane::Magnitude;
                w.magnitude_confirmed_resident = false;
                w.last_magnitude_model = None;
                w.last_magnitude_pending_model = None;
                w.last_magnitude_confirmed_at = None;
                w.last_magnitude_instance_id = None;
                if should_bump_epoch {
                    w.ownership_epoch = w.ownership_epoch.wrapping_add(1);
                }
            }
            let ipc_managed_pid_before = ipc_excl
                .as_ref()
                .and_then(|lk| lk.observed_managed_pid)
                .or(w.last_observed_managed_pid);
            let ipc_pending_before = ipc_excl
                .as_ref()
                .and_then(|lk| lk.observed_startup_pending_owner_pid)
                .or(w.last_observed_startup_pending_owner_pid);
            let ipc_pending_bin_before = if ipc_excl
                .as_ref()
                .and_then(|lk| lk.observed_startup_pending_owner_pid)
                .is_some()
            {
                ipc_excl
                    .as_ref()
                    .and_then(|lk| lk.observed_startup_pending_bin_name.clone())
            } else {
                w.last_observed_startup_pending_bin_name.clone()
            };
            let mut preload_state = PreloadCheckState::Unknown;

            if let Some(ref ok) = ollama_origin_now {
                w.last_known_ollama_origin = Some(ok.clone());
                w.unresolved_ollama_origins.insert(ok.clone());
                if !model_key.is_empty() {
                    // H-04: Reconcile live `/api/ps` so vanished owned models expire AND external preloads are NEVER claimed!
                    match self.probe_ollama_inventory(ok).await {
                        OllamaInventoryProbe::Ready(resident) => {
                            let prev_owned_len = w.owned_ollama_models.len();
                            w.owned_ollama_models.retain(|(o, m)| {
                                o != ok || resident.iter().any(|rm| ollama_model_matches(rm, m))
                            });
                            if w.owned_ollama_models.len() != prev_owned_len {
                                w.ownership_epoch = w.ownership_epoch.wrapping_add(1);
                            }
                            let is_resident_now =
                                resident.iter().any(|rm| ollama_model_matches(rm, &model_key));
                            let still_owned = w
                                .owned_ollama_models
                                .iter()
                                .any(|(o, m)| o == ok && ollama_model_matches(m, &model_key));
                            if is_resident_now {
                                if still_owned {
                                    preload_state = PreloadCheckState::AlreadyOwned;
                                } else {
                                    w.externally_owned_ollama_models
                                        .insert((ok.clone(), model_key.clone()));
                                    preload_state = PreloadCheckState::ConfirmedExternal;
                                }
                            } else {
                                w.externally_owned_ollama_models
                                    .retain(|(o, m)| !(o == ok && ollama_model_matches(m, &model_key)));
                                preload_state = PreloadCheckState::ConfirmedAbsent;
                            }
                        }
                        OllamaInventoryProbe::Offline
                        | OllamaInventoryProbe::Malformed(_)
                        | OllamaInventoryProbe::Error(_) => {
                            preload_state = PreloadCheckState::Unknown;
                        }
                    }
                }
            }

            // H-03: Determine actually ALIVE local managed PID (reaping any stale exited handle first!)
            let local_live_managed_pid = {
                let mut st = self.inner.write().await;
                if let Some(m) = st.managed.as_mut() {
                    if m.child.try_wait().ok().flatten().is_some() {
                        st.managed = None;
                        st.status = "idle_unloaded".to_string();
                        None
                    } else {
                        m.pid
                    }
                } else {
                    None
                }
            };
            let foreign_managed_alive = ipc_managed_pid_before
                .map(|pid| Some(pid) != local_live_managed_pid && is_os_pid_alive(pid))
                .unwrap_or(false);

            let mag_origin_now = (target_lane == ActiveGpuLane::Magnitude)
                .then(|| Self::magnitude_origin_from_endpoint(resolved_endpoint))
                .flatten();
            // Codex R31 P1 #3 + R32 P1 #1/#2 + R35 P1 #1: Resolve ALL previous/unresolved Magnitude
            // origins centrally — preserving BOTH retained and observed origins across chain resets!
            let prev_mag_was_active =
                Self::was_magnitude_previously_active(&w, ipc_lane_before, ipc_excl.as_ref());
            let other_mag_origins = Self::resolve_all_previous_magnitude_origins(
                &w,
                ipc_excl.as_ref(),
                mag_origin_now.as_deref(),
            );
            let mag_origin_changed = target_lane == ActiveGpuLane::Magnitude
                && prev_mag_was_active
                && !other_mag_origins.is_empty();

            let cross_proc_diverged = needs_mutual_exclusion
                && ipc_excl.is_some()
                && ipc_lane_before != target_lane;
            let needs_mag_reconcile = needs_mutual_exclusion
                && target_lane == ActiveGpuLane::Magnitude
                && (w.active_lane != ActiveGpuLane::Magnitude
                    || mag_origin_changed
                    || cross_proc_diverged
                    || ipc_sync_diverged
                    || !w.unresolved_ollama_origins.is_empty()
                    || local_live_managed_pid.is_some()
                    || foreign_managed_alive
                    || ipc_pending_before.is_some()
                    || w.last_reconciled_at
                        .map(|t| t.elapsed() >= Duration::from_secs(5))
                        .unwrap_or(true));

            if needs_mag_reconcile {
                if mag_origin_changed {
                    tracing::info!(
                        other_origins = ?other_mag_origins,
                        new_origin = ?mag_origin_now,
                        "WDDM Mutual VRAM Exclusion: switching Magnitude origin — evicting all previous Magnitude servers first"
                    );
                    self.evict_all_magnitude_origins_verified(
                        cfg,
                        &mut w,
                        ipc_excl.as_mut(),
                        mag_origin_now.as_deref(),
                    )
                    .await?;
                }
                let stopped_live_pid = self.unload_managed_unlocked().await?;
                self.guard_foreign_managed_owner_with_pending(
                    ipc_managed_pid_before,
                    ipc_pending_before,
                    ipc_pending_bin_before.as_deref(),
                    stopped_live_pid,
                    "acionar Magnitude",
                )?;
                let evicted_ollama = self
                    .evict_and_reconcile_owned_ollama_with_ipc(cfg, &mut w, ipc_excl.as_mut())
                    .await?;
                if stopped_live_pid.is_some() || evicted_ollama > 0 {
                    tracing::info!(
                        stopped_llama = stopped_live_pid.is_some(),
                        evicted_ollama,
                        vram_mb = ?vram_mb,
                        "WDDM Mutual VRAM Exclusion: verified free GPU before Magnitude execution"
                    );
                }
                // Codex R46 P2 #5: Defer `w.active_lane = ActiveGpuLane::Magnitude` and
                // `w.last_reconciled_at` until AFTER Magnitude RAM admission succeeds below!
            } else if needs_mutual_exclusion
                && (w.active_lane != target_lane
                    || cross_proc_diverged
                    || (target_lane != ActiveGpuLane::Magnitude && prev_mag_was_active)
                    || (target_lane != ActiveGpuLane::ManagedLlama
                        && (local_live_managed_pid.is_some()
                            || foreign_managed_alive
                            || ipc_pending_before.is_some()))
                    || (target_lane == ActiveGpuLane::Other
                        && !w.unresolved_ollama_origins.is_empty()))
            {
                // Codex R27 P1 #2 + R28 P1 #2 + R29 P1 #1 + R30 P1 #1/#2 + R32 P1 #1/#2:
                // 1) Clear warm confirmation/timestamp while KEEPING `ActiveGpuLane::Magnitude` + origin in IPC
                // 2) Verify Magnitude eviction against the exact centrally resolved previous origin
                // 3) ONLY AFTER verified eviction, clear Magnitude lane + origin in IPC!
                match target_lane {
                    ActiveGpuLane::Ollama => {
                        if prev_mag_was_active {
                            tracing::info!(
                                "GPU Residency Coordinator: Magnitude turns drained; transitioning back to Ollama"
                            );
                            self.evict_all_magnitude_origins_verified(
                                cfg,
                                &mut w,
                                ipc_excl.as_mut(),
                                None,
                            )
                            .await?;
                        }
                        let stopped_live_pid = self.unload_managed_unlocked().await?;
                        self.guard_foreign_managed_owner_with_pending(
                            ipc_managed_pid_before,
                            ipc_pending_before,
                            ipc_pending_bin_before.as_deref(),
                            stopped_live_pid,
                            "acionar Ollama",
                        )?;
                    }
                    ActiveGpuLane::Other => {
                        if prev_mag_was_active {
                            self.evict_all_magnitude_origins_verified(
                                cfg,
                                &mut w,
                                ipc_excl.as_mut(),
                                None,
                            )
                            .await?;
                        }
                        let stopped_live_pid = self.unload_managed_unlocked().await?;
                        self.guard_foreign_managed_owner_with_pending(
                            ipc_managed_pid_before,
                            ipc_pending_before,
                            ipc_pending_bin_before.as_deref(),
                            stopped_live_pid,
                            "acionar outro servidor local",
                        )?;
                        let _ = self
                            .evict_and_reconcile_owned_ollama_with_ipc(cfg, &mut w, ipc_excl.as_mut())
                            .await?;
                    }
                    ActiveGpuLane::ManagedLlama => {
                        self.guard_foreign_managed_owner_with_pending(
                            ipc_managed_pid_before,
                            ipc_pending_before,
                            ipc_pending_bin_before.as_deref(),
                            local_live_managed_pid,
                            "acionar llama-server",
                        )?;
                        if prev_mag_was_active {
                            tracing::info!(
                                "GPU Residency Coordinator: Magnitude turns drained; transitioning back to managed llama-server"
                            );
                            self.evict_all_magnitude_origins_verified(
                                cfg,
                                &mut w,
                                ipc_excl.as_mut(),
                                None,
                            )
                            .await?;
                        }
                    }
                    ActiveGpuLane::Magnitude | ActiveGpuLane::None => {}
                }
                let prev_lane = w.active_lane;
                w.active_lane = target_lane;
                w.last_reconciled_at = Some(Instant::now());
                // R12 (P1): Only clear Magnitude confirmation & bump ownership_epoch on Magnitude -> non-Magnitude
                // transitions; never bump epoch on same-lane Ollama -> Ollama reconciliation!
                if prev_lane == ActiveGpuLane::Magnitude && target_lane != ActiveGpuLane::Magnitude {
                    w.last_magnitude_model = None;
                    w.last_magnitude_pending_model = None;
                    w.magnitude_confirmed_resident = false;
                    w.last_magnitude_confirmed_at = None;
                    w.last_magnitude_instance_id = None;
                    w.ownership_epoch = w.ownership_epoch.wrapping_add(1);
                }
            } else {
                if needs_mutual_exclusion && (foreign_managed_alive || ipc_pending_before.is_some()) {
                    self.guard_foreign_managed_owner_with_pending(
                        ipc_managed_pid_before,
                        ipc_pending_before,
                        ipc_pending_bin_before.as_deref(),
                        local_live_managed_pid,
                        "manter inferência local",
                    )?;
                }
                let prev_lane = w.active_lane;
                if target_lane != ActiveGpuLane::Magnitude {
                    w.active_lane = target_lane;
                    w.last_reconciled_at = Some(Instant::now());
                }
                if prev_lane == ActiveGpuLane::Magnitude && target_lane != ActiveGpuLane::Magnitude {
                    w.last_magnitude_model = None;
                    w.last_magnitude_pending_model = None;
                    w.magnitude_confirmed_resident = false;
                    w.last_magnitude_confirmed_at = None;
                    w.last_magnitude_instance_id = None;
                    w.ownership_epoch = w.ownership_epoch.wrapping_add(1);
                }
            }

            // Codex R29 P1 #2 + R30 P1 #2 + P2 #9:
            // - Record exact Magnitude origin in memory + IPC so eviction NEVER probes the wrong port!
            // - Detect cross-process AND local Magnitude model switching (`B != A`) — OR unknown
            //   previous model when an IPC warm timestamp exists — and clear confirmation + warm
            //   timestamp BEFORE returning the guard and BEFORE `chat_once` is polled!
            let mut newly_published_mag_origin = false;
            if target_lane == ActiveGpuLane::Magnitude {
                let origin_already_known = mag_origin_now.as_deref().is_some_and(|o| {
                    w.last_magnitude_origin.as_deref() == Some(o)
                        || w.unresolved_magnitude_origins.contains(o)
                        || ipc_excl.as_ref().is_some_and(|lk| {
                            lk.observed_last_magnitude_origin.as_deref() == Some(o)
                                || lk
                                    .observed_unresolved_magnitude_origins
                                    .iter()
                                    .any(|u| u == o)
                        })
                });
                // Codex R45 P2 #8: Check live Magnitude RAM admission STRICTLY BEFORE publishing
                // `mag_origin_now` or `ActiveGpuLane::Magnitude` into memory or IPC so a rejected
                // cold load on a custom Magnitude endpoint NEVER leaves an unused origin requiring
                // manual stop on future transitions!
                if enforce_magnitude_ram_admission {
                    let live_same_instance = if !mag_origin_changed
                        && w.magnitude_confirmed_resident
                        && w.last_magnitude_origin == mag_origin_now
                        && !model_key.is_empty()
                        && w.last_magnitude_model
                            .as_deref()
                            .is_some_and(|prev| prev.eq_ignore_ascii_case(&model_key))
                        && w.last_magnitude_confirmed_at
                            .is_some_and(|t| t.elapsed() < Duration::from_secs(Self::MAGNITUDE_WARM_WINDOW_SECS))
                        && w.last_magnitude_instance_id.is_some()
                    {
                        if let Some(orig) = mag_origin_now.as_deref() {
                            match tokio::time::timeout(
                                Duration::from_secs(3),
                                self.probe_magnitude_health_instance(orig),
                            )
                            .await
                            {
                                Ok((MagnitudeHealthProbe::Ready, Some(cur))) => {
                                    w.last_magnitude_instance_id.as_deref() == Some(cur.as_str())
                                }
                                _ => false,
                            }
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if let Err(e) = self.check_cold_load_ram_admission_for(
                        cfg,
                        resolved_endpoint,
                        active_model,
                        false,
                        live_same_instance,
                        None,
                        "carregar modelo",
                    ) {
                        if !live_same_instance {
                            if w.magnitude_confirmed_resident
                                || w.last_magnitude_confirmed_at.is_some()
                                || w.last_magnitude_instance_id.is_some()
                                || w.last_magnitude_model.is_some()
                                || w.last_magnitude_pending_model.is_some()
                            {
                                w.magnitude_confirmed_resident = false;
                                w.last_magnitude_confirmed_at = None;
                                w.last_magnitude_instance_id = None;
                                w.last_magnitude_model = None;
                                w.last_magnitude_pending_model = None;
                                w.ownership_epoch = w.ownership_epoch.wrapping_add(1);
                            }
                            if let Some(ref mut lk) = ipc_excl {
                                if lk.observed_last_magnitude_used_unix_secs.is_some() {
                                    lk.set_last_magnitude_used_unix_secs(None);
                                    if lk.persist_current_state().is_ok() {
                                        commit_ipc_sync(&mut w, lk);
                                    }
                                }
                            }
                        }
                        return Err(e);
                    }
                }
                // Codex R46 P2 #5: Publish `active_lane = Magnitude` and `last_reconciled_at`
                // ONLY AFTER live RAM admission has passed!
                w.active_lane = ActiveGpuLane::Magnitude;
                w.last_reconciled_at = Some(Instant::now());
                newly_published_mag_origin = mag_origin_now.is_some() && !origin_already_known;
                if mag_origin_changed {
                    w.last_magnitude_model = None;
                    w.last_magnitude_pending_model = None;
                    w.magnitude_confirmed_resident = false;
                    w.last_magnitude_confirmed_at = None;
                    w.last_magnitude_instance_id = None;
                    w.ownership_epoch = w.ownership_epoch.wrapping_add(1);
                    if let Some(ref mut lk) = ipc_excl {
                        lk.set_last_magnitude_used_unix_secs(None);
                        lk.set_last_magnitude_model(None);
                    }
                }
                w.last_magnitude_origin = mag_origin_now.clone();
                if let Some(ref mut lk) = ipc_excl {
                    lk.set_last_magnitude_origin(mag_origin_now);
                }
                if !model_key.is_empty() {
                    let local_mismatch = w
                        .last_magnitude_model
                        .as_deref()
                        .is_some_and(|prev| !prev.eq_ignore_ascii_case(&model_key));
                    let pending_mismatch = w
                        .last_magnitude_pending_model
                        .as_deref()
                        .is_some_and(|prev| !prev.eq_ignore_ascii_case(&model_key));
                    let ipc_prev_model = ipc_excl
                        .as_ref()
                        .and_then(|lk| lk.observed_last_magnitude_model.as_deref());
                    let ipc_has_warm_ts = ipc_excl
                        .as_ref()
                        .and_then(|lk| lk.observed_last_magnitude_used_unix_secs)
                        .is_some();
                    let ipc_mismatch_or_unknown = match ipc_prev_model {
                        Some(prev) => !prev.eq_ignore_ascii_case(&model_key),
                        None => ipc_has_warm_ts && w.last_magnitude_model.is_none(),
                    };
                    if local_mismatch || pending_mismatch || ipc_mismatch_or_unknown {
                        w.last_magnitude_model = None;
                        w.magnitude_confirmed_resident = false;
                        w.last_magnitude_confirmed_at = None;
                        w.last_magnitude_instance_id = None;
                        w.ownership_epoch = w.ownership_epoch.wrapping_add(1);
                        if let Some(ref mut lk) = ipc_excl {
                            lk.set_last_magnitude_used_unix_secs(None);
                            lk.set_last_magnitude_model(None);
                        }
                    }
                    // Codex R34 P1 #2: Record the admitted target model immediately (even before
                    // post-turn confirmation!) so any overlapping request for a different model B
                    // triggers `pending_mismatch` and bumps `ownership_epoch`!
                    w.last_magnitude_pending_model = Some(model_key.clone());
                }
            }

            if let Some(ref mut lk) = ipc_excl {
                // H-03 + F-M01: Persist live managed PID AND preserve any unresolved foreign
                // `startup_pending_owner_pid` + `startup_pending_bin_name` independently of VRAM size!
                let own_live_pid_after = {
                    let mut st = self.inner.write().await;
                    if let Some(m) = st.managed.as_mut() {
                        if m.child.try_wait().ok().flatten().is_some() {
                            st.managed = None;
                            st.status = "idle_unloaded".to_string();
                            None
                        } else {
                            m.pid
                        }
                    } else {
                        None
                    }
                };
                let persisted_managed_pid = if own_live_pid_after.is_some() {
                    own_live_pid_after
                } else if !needs_mutual_exclusion && foreign_managed_alive {
                    ipc_managed_pid_before
                } else {
                    None
                };
                lk.set_unresolved_ollama_origins(&w.unresolved_ollama_origins);
                lk.set_owned_ollama_models(&w.owned_ollama_models);
                lk.set_unresolved_magnitude_origins(&w.unresolved_magnitude_origins);
                lk.write_state_preserving_foreign_pending(target_lane, persisted_managed_pid)?;
                commit_ipc_sync(&mut w, lk);
            }

            let epoch = w.ownership_epoch;
            let synced_rev = w.last_synced_ipc_revision;
            let synced_nonce = w.last_synced_ipc_nonce.clone();
            let synced_chain_id = w.last_synced_ipc_chain_id.clone();
            let had_ipc_excl = ipc_excl.is_some();
            drop(ipc_excl);
            let ipc_shared = CrossProcessGpuLock::acquire(self.ipc_lock_path.clone(), false).await?;
            // R13/R15/R17 (P1): Require lane, IPC revision, nonce, AND chain_id continuity across
            // excl -> shared reacquisition so delete-and-recreate ABA resets always retry and clear stale state.
            let confirmed_same_lane = match &ipc_shared {
                Some(lk) => {
                    let lane_ok = lk.observed_lane == target_lane;
                    let rev_ok = if had_ipc_excl {
                        lk.observed_has_state_file
                            && lk.observed_state_revision == synced_rev
                            && lk.observed_state_nonce.is_some()
                            && lk.observed_state_nonce == synced_nonce
                            && lk.observed_state_chain_id.is_some()
                            && lk.observed_state_chain_id == synced_chain_id
                    } else {
                        !lk.observed_has_state_file
                            || (lk.observed_state_revision == synced_rev
                                && lk.observed_state_nonce.is_some()
                                && lk.observed_state_nonce == synced_nonce
                                && lk.observed_state_chain_id.is_some()
                                && lk.observed_state_chain_id == synced_chain_id)
                    };
                    lane_ok && rev_ok
                }
                None => true,
            };
            if confirmed_same_lane {
                return Ok((
                    w.downgrade(),
                    ipc_shared,
                    preload_state,
                    epoch,
                    newly_published_mag_origin,
                ));
            }
            drop(ipc_shared);
            drop(w);
        }

        Err(anyhow!(
            "GPU Residency Coordinator: contenção contínua entre processos ao transitar para `{}`.",
            target_lane.as_tag()
        ))
    }

    async fn ensure_ready_scoped(
        &self,
        cfg: &LocalEngineConfig,
        require_loopback: bool,
        pinned: bool,
    ) -> Result<(String, String)> {
        // H-07: Enforce strict URL & HTTPS validation BEFORE probing or dispatching!
        let norm_ep =
            LocalEngineConfig::parse_and_validate_endpoint(&cfg.endpoint, &cfg.mode, require_loopback)?;
        let wants_magnitude = LocalEngineConfig::is_magnitude_endpoint(&norm_ep);
        // F-M05: Honor explicit `primary_backend = "ollama"` on custom ports / prefixed gateways too,
        // so an offline custom-port Ollama NEVER falls through to generic auto fallback or managed startup!
        let explicit_primary_ollama = cfg
            .primary_backend
            .as_deref()
            .map(|b| b.eq_ignore_ascii_case("ollama"))
            .unwrap_or(false)
            && !wants_magnitude
            && !LocalEngineConfig::is_lm_studio_endpoint(&norm_ep)
            && !LocalEngineConfig::is_llama_server_endpoint(&norm_ep);
        let wants_ollama = (LocalEngineConfig::is_ollama_endpoint(&norm_ep)
            || explicit_primary_ollama)
            && cfg.mode != "managed_llama_server";

        // M-11: Reconcile tracked managed llama-server identity BEFORE accepting an already-online
        // endpoint so switching managed config from model A to model B ALWAYS triggers clean restart!
        let mut managed_needs_restart = false;
        if cfg.mode == "managed_llama_server" {
            let norm_req_mp = cfg
                .model_path
                .as_deref()
                .map(|p| p.replace('\\', "/").to_ascii_lowercase())
                .unwrap_or_default();
            let mut st = self.inner.write().await;
            if let Some(m) = st.managed.as_mut() {
                if let Ok(Some(_)) = m.child.try_wait() {
                    st.managed = None;
                } else if !m.model.eq_ignore_ascii_case(&cfg.model)
                    || (!norm_req_mp.is_empty() && !m.model_path.eq_ignore_ascii_case(&norm_req_mp))
                {
                    managed_needs_restart = true;
                }
            }
        }
        if managed_needs_restart {
            let status = self.start_managed_scoped(cfg, require_loopback).await?;
            if status.status == "ready" {
                return Ok((status.active_endpoint, status.active_model));
            }
            return Err(anyhow!(
                "Falha ao reiniciar motor gerenciado para o modelo `{}`.",
                cfg.model
            ));
        }

        let backends = self.probe_backends_filtered(cfg, require_loopback).await;

        // M-04 + M-11 + H-08 + M6: Match exact configured endpoint using case-sensitive-path comparator;
        // ONLY allow `"ollama"` label fallback for the canonical default IPv4/localhost Ollama endpoint!
        let is_default_ipv4_ollama =
            LocalEngineConfig::is_canonical_default_ipv4_ollama_endpoint(&norm_ep);
        let primary_cred_fp = cred_fingerprint(cfg.effective_api_key());
        let matched = backends
            .iter()
            .find(|b| {
                b.online
                    && LocalEngineConfig::endpoints_equal(&b.endpoint, &norm_ep)
                    && b.cred_fingerprint == primary_cred_fp
            })
            .or_else(|| {
                if !pinned && wants_ollama && is_default_ipv4_ollama {
                    backends.iter().find(|b| {
                        b.name == "ollama"
                            && b.online
                            && b.cred_fingerprint == primary_cred_fp
                            && LocalEngineConfig::is_canonical_default_ipv4_ollama_endpoint(&b.endpoint)
                    })
                } else {
                    None
                }
            });

        if let Some(b) = matched {
            let model = if cfg.mode == "managed_llama_server" {
                // M-11: Never silently execute an unrelated model advertised on the managed port!
                managed_model_matches_advertised(&b.models, &cfg.model, cfg.model_path.as_deref())
                    .ok_or_else(|| {
                        anyhow!(
                            "Servidor em `{}` anuncia [{}] em vez do modelo gerenciado esperado `{}`.",
                            b.endpoint,
                            b.models.join(", "),
                            cfg.model
                        )
                    })?
            } else {
                resolve_model_for_endpoint(
                    &b.models,
                    &cfg.model,
                    &b.endpoint,
                    cfg.primary_backend.as_deref(),
                    pinned,
                )?
            };
            let mut st = self.inner.write().await;
            st.last_used = Some(Instant::now());
            st.status = "ready".to_string();
            st.active_endpoint = b.endpoint.clone();
            st.active_model = model.clone();
            return Ok((b.endpoint.clone(), model));
        }

        // If user explicitly targeted Magnitude, try safe on-demand auto-start on default :10100 first!
        if wants_magnitude {
            if Self::is_default_magnitude_origin(&norm_ep) && self.try_start_magnitude().await {
                let re_probed = self.probe_backends_filtered(cfg, require_loopback).await;
                if let Some(b) = re_probed.iter().find(|b| {
                    b.online
                        && LocalEngineConfig::endpoints_equal(&b.endpoint, &norm_ep)
                        && b.cred_fingerprint == primary_cred_fp
                }) {
                    let model = resolve_model_for_endpoint(
                        &b.models,
                        &cfg.model,
                        &b.endpoint,
                        Some("magnitude"),
                        pinned,
                    )?;
                    let mut st = self.inner.write().await;
                    st.last_used = Some(Instant::now());
                    st.status = "ready".to_string();
                    st.active_endpoint = b.endpoint.clone();
                    st.active_model = model.clone();
                    return Ok((b.endpoint.clone(), model));
                }
            }
            let hint = if Self::find_magnitude_bin().is_some() {
                "Magnitude está instalado, mas não respondeu em :10100. Tente clicar em \"Iniciar Magnitude\" em Ajustes ou rode `magnitude serve`."
            } else {
                "Magnitude não está instalado neste PC. Instale em https://magnitude.dev ou conclua esta fatia na faixa rápida / frontier."
            };
            return Err(anyhow!("Magnitude ({norm_ep}) está offline. {hint}"));
        }
        // C13-M09: Permit cold startup of the EXACT configured managed `llama-server` model before
        // returning pinned-offline, while keeping all non-managed endpoints strictly pinned!
        if pinned
            && cfg.mode == "managed_llama_server"
            && cfg
                .model_path
                .as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
        {
            let status = self.start_managed_scoped(cfg, require_loopback).await?;
            if status.status == "ready" {
                return Ok((status.active_endpoint, status.active_model));
            }
            return Err(anyhow!(
                "Falha ao iniciar motor gerenciado fixado ({norm_ep}) para o modelo `{}`.",
                cfg.model
            ));
        }
        if pinned {
            return Err(anyhow!(
                "Backend fixado ({norm_ep}) para o modelo `{}` está offline ou indisponível.",
                cfg.model
            ));
        }

        // M6: Restrict automatic Ollama startup and label-based fallback STRICTLY to the canonical
        // default IPv4/localhost endpoint (`127.0.0.1:11434` / `localhost:11434`) — an offline explicit
        // external Ollama endpoint (e.g. `127.0.0.2:11434`, `[::1]:11434`, `:18080`, `/Team/v1`) MUST
        // fail cleanly instead of silently routing to a different local daemon!
        if wants_ollama {
            if is_default_ipv4_ollama && self.try_start_ollama().await {
                let re_probed = self.probe_backends_filtered(cfg, require_loopback).await;
                if let Some(b) = re_probed
                    .iter()
                    .find(|b| {
                        b.online
                            && LocalEngineConfig::endpoints_equal(&b.endpoint, &norm_ep)
                            && b.cred_fingerprint == primary_cred_fp
                    })
                    .or_else(|| {
                        re_probed.iter().find(|b| {
                            b.name == "ollama"
                                && b.online
                                && b.cred_fingerprint == primary_cred_fp
                                && LocalEngineConfig::is_canonical_default_ipv4_ollama_endpoint(&b.endpoint)
                        })
                    })
                {
                    let model = resolve_model_for_endpoint(
                        &b.models,
                        &cfg.model,
                        &b.endpoint,
                        Some("ollama"),
                        false,
                    )?;
                    let mut st = self.inner.write().await;
                    st.last_used = Some(Instant::now());
                    st.status = "ready".to_string();
                    st.active_endpoint = b.endpoint.clone();
                    st.active_model = model.clone();
                    st.last_error = None;
                    return Ok((b.endpoint.clone(), model));
                }
            }
            return Err(anyhow!(
                "Ollama ({norm_ep}) está offline ou indisponível. Inicie o serviço Ollama correspondente ou conclua esta fatia direto no frontier sem reenviar."
            ));
        }

        // If managed model_path is configured (and endpoint is not Ollama/Magnitude), start llama-server on demand
        if (cfg.mode == "managed_llama_server" || cfg.mode == "auto")
            && cfg
                .model_path
                .as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
        {
            let status = self.start_managed_scoped(cfg, require_loopback).await?;
            if status.status == "ready" {
                return Ok((status.active_endpoint, status.active_model));
            }
        }

        // Fallback to any discovered LOCAL loopback OpenAI-compatible engine — H-07 + N-M02:
        // Uses the EXACT same eligibility rules as `status_scoped()` (strictly excluding `coder-lane` & remote hosts).
        if let Some((b, model)) = Self::select_primary_online_backend(cfg, &backends, &norm_ep, true) {
            let mut st = self.inner.write().await;
            st.last_used = Some(Instant::now());
            st.status = "ready".to_string();
            st.active_endpoint = b.endpoint.clone();
            st.active_model = model.clone();
            return Ok((b.endpoint.clone(), model));
        }

        Err(anyhow!(
            "No local LLM engine reachable (probed {}, :10100/inference/v1 Magnitude, :8080, :1234, :11434). Start Ollama / Magnitude / llama-server / LM Studio or finish this slice directly in frontier.",
            cfg.endpoint
        ))
    }

    pub async fn chat(
        &self,
        cfg: &LocalEngineConfig,
        messages: &[Value],
        tools: Option<&[Value]>,
        temperature: f32,
        max_tokens: u32,
    ) -> Result<ChatCompletion> {
        self.chat_scoped(cfg, messages, tools, temperature, max_tokens, false, false)
            .await
    }

    /// Strict loopback-only inference for `--local-only` and sensitive-secret reviews:
    /// fails closed if the resolved or configured endpoint is NOT a verified loopback host.
    pub async fn chat_loopback_only(
        &self,
        cfg: &LocalEngineConfig,
        messages: &[Value],
        tools: Option<&[Value]>,
        temperature: f32,
        max_tokens: u32,
    ) -> Result<ChatCompletion> {
        self.chat_scoped(cfg, messages, tools, temperature, max_tokens, true, false)
            .await
    }

    /// H-06 + M-09: Strictly loopback-only, pinned backend + pinned model inference for AutoResearch
    /// shootouts (zero credential carryover, zero transparent rerouting or model failover).
    pub async fn chat_pinned_local(
        &self,
        cfg: &LocalEngineConfig,
        messages: &[Value],
        tools: Option<&[Value]>,
        temperature: f32,
        max_tokens: u32,
    ) -> Result<ChatCompletion> {
        self.chat_scoped(cfg, messages, tools, temperature, max_tokens, true, true)
            .await
    }

    /// C12-M15: Coder-lane inference entrypoint that pins explicitly configured coder/external
    /// lanes strictly to the configured model & backend so runtime execution agrees with
    /// `coder_model_present` / `coder_ready` (never silently substituting an unrelated model).
    pub async fn chat_for_coder_lane(
        &self,
        cfg: &LocalEngineConfig,
        pinned: bool,
        messages: &[Value],
        tools: Option<&[Value]>,
        temperature: f32,
        max_tokens: u32,
    ) -> Result<ChatCompletion> {
        self.chat_scoped(cfg, messages, tools, temperature, max_tokens, false, pinned)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn chat_scoped(
        &self,
        cfg: &LocalEngineConfig,
        messages: &[Value],
        tools: Option<&[Value]>,
        temperature: f32,
        max_tokens: u32,
        require_loopback: bool,
        pinned: bool,
    ) -> Result<ChatCompletion> {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        let _in_flight_guard = InFlightGuard(self.in_flight.clone());
        let (endpoint, model) = self.ensure_ready_scoped(cfg, require_loopback, pinned).await?;
        if require_loopback && !Self::is_loopback_endpoint(&endpoint) {
            return Err(anyhow!(
                "Modo --local-only bloqueou inferência: endpoint resolvido (`{endpoint}`) não é loopback."
            ));
        }
        // M-05: Associate managed child strictly with its OWN active endpoint so an alive managed
        // llama-server on :8080 NEVER contaminates Ollama or Magnitude runtime dispatch!
        let managed_llama_active_for_endpoint = self
            .inner
            .read()
            .await
            .managed
            .as_ref()
            .map(|m| LocalEngineConfig::endpoints_equal(&m.endpoint, &endpoint))
            .unwrap_or(false);
        let is_magnitude = LocalEngineConfig::is_magnitude_endpoint(&endpoint);
        let is_lm_studio = LocalEngineConfig::is_lm_studio_endpoint(&endpoint);
        let is_llama_port = LocalEngineConfig::is_llama_server_endpoint(&endpoint);
        let norm_cfg_ep = crate::config::EquinoxConfig::normalize_local_endpoint(&cfg.endpoint, &cfg.mode);
        let endpoint_matches_cfg =
            !norm_cfg_ep.is_empty() && LocalEngineConfig::endpoints_equal(&endpoint, &norm_cfg_ep);
        // M-06: Only honor `primary_backend == Some("ollama")` when dispatching to the exact
        // configured endpoint (NEVER misclassifying LM Studio / Magnitude / llama-server as Ollama)!
        let explicit_primary_ollama = endpoint_matches_cfg
            && cfg
                .primary_backend
                .as_deref()
                .map(|b| b.eq_ignore_ascii_case("ollama"))
                .unwrap_or(false);
        let matches_test_ollama_override = self
            .ollama_base_override
            .as_deref()
            .and_then(|ov| {
                let ov_base = LocalEngineConfig::canonicalize_native_ollama_base(ov)
                    .unwrap_or_else(|| ov.trim_end_matches('/').to_string());
                LocalEngineConfig::ollama_native_api_base_from_endpoint(&endpoint)
                    .map(|ob| ob == ov_base)
            })
            .unwrap_or(false);
        let is_ollama = (LocalEngineConfig::is_ollama_endpoint(&endpoint)
            || explicit_primary_ollama
            || matches_test_ollama_override)
            && !managed_llama_active_for_endpoint
            && !is_magnitude
            && !is_lm_studio
            && !is_llama_port;
        let is_local_gpu_dest = Self::is_loopback_endpoint(&endpoint);
        let target_lane = if is_magnitude {
            ActiveGpuLane::Magnitude
        } else if is_ollama {
            ActiveGpuLane::Ollama
        } else if managed_llama_active_for_endpoint || is_llama_port {
            ActiveGpuLane::ManagedLlama
        } else {
            ActiveGpuLane::Other
        };

        // H-05: Enforce spill-aware cold-load RAM admission for EVERY potentially cold local inference!
        if is_local_gpu_dest {
            let mut probe_le = cfg.clone();
            probe_le.endpoint = endpoint.clone();
            probe_le.model = model.clone();
            probe_le.coder_model = None;
            probe_le.coder_endpoint = None;
            probe_le.coder_backend = None;
            let resident_now = self.is_model_resident(&probe_le).await;
            self.check_cold_load_ram_admission_for(
                cfg,
                &endpoint,
                &model,
                false,
                resident_now,
                None,
                "carregar modelo",
            )?;
        }

        // H-03 + H-04 + C2-H04 + C11-M06 + C12-M06: Hold GPU residency guard across local inference
        // turns ONLY — remote HTTPS endpoints do NOT consume local WDDM VRAM and MUST NOT clobber
        // local GPU lock state!
        struct MagnitudeTurnBinding {
            ipc_rev: u64,
            ipc_nonce: Option<String>,
            ipc_chain_id: Option<String>,
            origin: Option<String>,
            model_key: String,
        }
        let (
            mut residency_guard,
            mut ipc_guard,
            preload_state_raw,
            primary_preload_state,
            primary_ownership_epoch,
            pre_turn_magnitude_instance_id,
            mag_turn_binding,
        ) = if is_local_gpu_dest {
            let (mut g, mut ipc, mut p_raw, mut ep, newly_published_mag_origin) = self
                .acquire_gpu_residency_guard_inner(
                    cfg,
                    &endpoint,
                    target_lane,
                    &model,
                    is_magnitude,
                )
                .await?;
            // F-H04 + C10-M05 + C11-M06 + Codex R28 P1 #1 + R30 P1 #3:
            // Immediately AFTER acquiring execution & IPC guards and BEFORE dispatching `chat_once`,
            // perform ONE live residency probe. If an Ollama fast-path `AlreadyOwned` assumption is
            // contradicted by live `/api/ps` (`ConfirmedAbsent` or `ConfirmedExternal`), durably
            // purge stale ownership from BOTH memory AND IPC BEFORE `chat_once` (so cancelling
            // `chat_once` via step timeout can NEVER leave stale ownership behind!).
            let (resident_post_guard, p_reconciled, pre_mag_id) = if is_ollama {
                if let Some(origin_base) = LocalEngineConfig::ollama_native_api_base_from_endpoint(&endpoint) {
                    let (mut r_ok, mut p_rec) = self
                        .reconcile_post_lock_ollama_residency(&origin_base, &model, p_raw)
                        .await;
                    if p_raw == PreloadCheckState::AlreadyOwned
                        && matches!(
                            p_rec,
                            PreloadCheckState::ConfirmedAbsent | PreloadCheckState::ConfirmedExternal
                        )
                    {
                        drop(ipc);
                        drop(g);
                        let _ = self
                            .reconcile_ollama_post_lock_observation(
                                &origin_base,
                                &model,
                                p_raw,
                                p_rec,
                                ep,
                            )
                            .await?;
                        let re = self
                            .acquire_gpu_residency_guard(cfg, &endpoint, target_lane, &model)
                            .await?;
                        g = re.0;
                        ipc = re.1;
                        p_raw = re.2;
                        ep = re.3;
                        let rec2 = self
                            .reconcile_post_lock_ollama_residency(&origin_base, &model, p_raw)
                            .await;
                        r_ok = rec2.0;
                        p_rec = rec2.1;
                    }
                    (r_ok, p_rec, None)
                } else {
                    (false, PreloadCheckState::Unknown, None)
                }
            } else if LocalEngineConfig::is_magnitude_endpoint(&endpoint) {
                let pre_id = if let Some(origin) = Self::magnitude_origin_from_endpoint(&endpoint) {
                    match tokio::time::timeout(
                        Duration::from_secs(3),
                        self.probe_magnitude_health_instance(&origin),
                    )
                    .await
                    {
                        Ok((MagnitudeHealthProbe::Ready, id)) => id,
                        _ => None,
                    }
                } else {
                    None
                };
                let local_resident = self.is_magnitude_model_resident_with_guard(&g, &model).await;
                let live_same_instance = local_resident
                    && matches!(
                        (g.last_magnitude_instance_id.as_deref(), pre_id.as_deref()),
                        (Some(exp), Some(cur)) if exp == cur
                    );
                (live_same_instance, p_raw, pre_id)
            } else {
                let mut probe_le = cfg.clone();
                probe_le.endpoint = endpoint.clone();
                probe_le.model = model.clone();
                probe_le.coder_model = None;
                probe_le.coder_endpoint = None;
                probe_le.coder_backend = None;
                (self.is_model_resident(&probe_le).await, p_raw, None)
            };
            if let Err(e) = self.check_cold_load_ram_admission_for(
                cfg,
                &endpoint,
                &model,
                false,
                resident_post_guard,
                None,
                "carregar modelo",
            ) {
                let rollback_rev = g.last_synced_ipc_revision;
                let rollback_nonce = g.last_synced_ipc_nonce.clone();
                let rollback_chain = g.last_synced_ipc_chain_id.clone();
                drop(ipc);
                drop(g);
                if LocalEngineConfig::is_magnitude_endpoint(&endpoint) && !resident_post_guard {
                    if newly_published_mag_origin {
                        self.rollback_provisional_magnitude_origin_bounded(
                            ep,
                            rollback_rev,
                            rollback_nonce,
                            rollback_chain,
                            &model.trim().to_ascii_lowercase(),
                            Self::magnitude_origin_from_endpoint(&endpoint),
                            Duration::from_secs(1),
                        )
                        .await;
                    } else {
                        self.invalidate_magnitude_residency_bounded(
                            Some(ep),
                            Duration::from_secs(1),
                        )
                        .await;
                    }
                }
                if is_ollama {
                    if let Some(origin_base) =
                        LocalEngineConfig::ollama_native_api_base_from_endpoint(&endpoint)
                    {
                        let _ = self
                            .reconcile_ollama_post_lock_observation(
                                &origin_base,
                                &model,
                                p_raw,
                                p_reconciled,
                                ep,
                            )
                            .await;
                    }
                }
                return Err(e);
            }
            let binding = if is_magnitude {
                Some(MagnitudeTurnBinding {
                    ipc_rev: g.last_synced_ipc_revision,
                    ipc_nonce: g.last_synced_ipc_nonce.clone(),
                    ipc_chain_id: g.last_synced_ipc_chain_id.clone(),
                    origin: g.last_magnitude_origin.clone(),
                    model_key: model.trim().to_ascii_lowercase(),
                })
            } else {
                None
            };
            (Some(g), ipc, p_raw, p_reconciled, ep, pre_mag_id, binding)
        } else {
            (
                None,
                None,
                PreloadCheckState::Unknown,
                PreloadCheckState::Unknown,
                0,
                None,
                None,
            )
        };
        let _magnitude_in_flight_guard =
            if is_local_gpu_dest && target_lane == ActiveGpuLane::Magnitude {
                self.magnitude_in_flight.fetch_add(1, Ordering::SeqCst);
                Some(InFlightGuard(self.magnitude_in_flight.clone()))
            } else {
                None
            };

        let primary = self
            .chat_once(
                cfg,
                &endpoint,
                &model,
                is_ollama,
                messages,
                tools,
                temperature,
                max_tokens,
                require_loopback,
            )
            .await;

        let primary_succeeded = primary.is_ok();
        if is_local_gpu_dest && target_lane == ActiveGpuLane::Magnitude {
            // Codex R29 P2 #6: Probe live Magnitude `/health` on BOTH succeeded AND failed turns
            // so a mid-turn daemon restart causing a connection reset or HTTP 500 ALSO clears
            // stale IPC warm timestamps cleanly!
            let post_turn_instance_id =
                if let Some(origin) = Self::magnitude_origin_from_endpoint(&endpoint) {
                    match tokio::time::timeout(
                        Duration::from_secs(2),
                        self.probe_magnitude_health_instance(&origin),
                    )
                    .await
                    {
                        Ok((MagnitudeHealthProbe::Ready, id)) => id,
                        _ => None,
                    }
                } else {
                    None
                };
            let confirmed_continuous_instance_id = match (
                pre_turn_magnitude_instance_id.as_deref(),
                post_turn_instance_id.as_deref(),
            ) {
                (Some(pre), Some(post)) if pre == post => Some(post.to_string()),
                _ => None,
            };
            let continuity_lost = confirmed_continuous_instance_id.is_none();
            drop(residency_guard);
            drop(ipc_guard);
            // Codex R28 P2 #4 & #5: Bound BOTH `residency_lock.write()` AND IPC acquisition
            // across success stamping, mid-turn restart IPC clearing, AND HTTP 409 cleanup!
            let post_deadline = Instant::now() + Duration::from_secs(3);
            if let Ok(mut w) = tokio::time::timeout(
                post_deadline.saturating_duration_since(Instant::now()),
                self.residency_lock.write(),
            )
            .await
            {
                // Codex R34 P1 #2: Bind post-turn Magnitude stamping strictly to the EXACT
                // `(ownership_epoch, ipc_rev, ipc_nonce, ipc_chain_id, origin, model)` captured
                // when this turn's guard was acquired — rejecting stale completions from an earlier
                // unconfirmed request even if a concurrent request for another model was cancelled!
                let binding_matches_local = mag_turn_binding.as_ref().is_some_and(|b| {
                    w.active_lane == ActiveGpuLane::Magnitude
                        && w.ownership_epoch == primary_ownership_epoch
                        && w.last_synced_ipc_revision == b.ipc_rev
                        && w.last_synced_ipc_nonce == b.ipc_nonce
                        && w.last_synced_ipc_chain_id == b.ipc_chain_id
                        && w.last_magnitude_origin == b.origin
                        && (w.last_magnitude_pending_model
                            .as_deref()
                            .is_some_and(|m| m.eq_ignore_ascii_case(&b.model_key))
                            || w.last_magnitude_model
                                .as_deref()
                                .is_some_and(|m| m.eq_ignore_ascii_case(&b.model_key)))
                });
                if let (true, Some(ref binding)) = (binding_matches_local, mag_turn_binding.as_ref())
                {
                    let ipc_matches_binding = |lk: &CrossProcessGpuLock| -> bool {
                        lk.observed_lane == ActiveGpuLane::Magnitude
                            && lk.observed_state_revision == binding.ipc_rev
                            && lk.observed_state_nonce == binding.ipc_nonce
                            && lk.observed_state_chain_id == binding.ipc_chain_id
                            && lk.observed_last_magnitude_origin == binding.origin
                    };
                    let clear_ipc_warm_bounded = |w: &mut ResidencyState,
                                                  ipc_excl_opt: Option<CrossProcessGpuLock>| {
                        if let Some(mut ipc_excl) = ipc_excl_opt {
                            if ipc_matches_binding(&ipc_excl) {
                                if ipc_excl.observed_last_magnitude_used_unix_secs.is_some()
                                    || ipc_excl.observed_last_magnitude_model.is_some()
                                {
                                    ipc_excl.set_last_magnitude_used_unix_secs(None);
                                    ipc_excl.set_last_magnitude_model(None);
                                    if ipc_excl.persist_current_state().is_ok() {
                                        commit_ipc_sync(w, &ipc_excl);
                                    }
                                }
                            } else {
                                // Codex R37 P1 #1: IPC disappeared, reset, rolled back, or diverged
                                // during an inference whose continuity could not be verified -> sync
                                // divergence AND re-anchor any retained origins/managed owners BEFORE
                                // releasing the exclusive IPC lock!
                                let _ = sync_residency_from_authoritative_ipc(w, &ipc_excl);
                                let _ = Self::reanchor_retained_magnitude_origin_if_ipc_lost(
                                    w,
                                    Some(&mut ipc_excl),
                                );
                            }
                        }
                    };
                    if primary_succeeded {
                        if let Some(stable_id) = confirmed_continuous_instance_id {
                            // Verify IPC continuity FIRST when cross-process IPC is enabled so a
                            // sibling process switch to another model/lane prevents even local
                            // warm certification of a stale model!
                            let mut allow_local_stamp = self.ipc_lock_path.is_none();
                            if self.ipc_lock_path.is_some() {
                                let rem = post_deadline.saturating_duration_since(Instant::now());
                                if !rem.is_zero() {
                                    if let Ok(Some(mut ipc_excl)) =
                                        CrossProcessGpuLock::try_acquire_bounded(
                                            self.ipc_lock_path.clone(),
                                            true,
                                            rem,
                                        )
                                        .await
                                    {
                                        if ipc_matches_binding(&ipc_excl) {
                                            let now_unix = std::time::SystemTime::now()
                                                .duration_since(std::time::UNIX_EPOCH)
                                                .map(|d| d.as_secs())
                                                .unwrap_or(0);
                                            let needs_stamp = ipc_excl
                                                .observed_last_magnitude_used_unix_secs
                                                .map(|prev| now_unix.saturating_sub(prev) >= 60)
                                                .unwrap_or(true)
                                                || ipc_excl.observed_last_magnitude_model.as_deref()
                                                    != Some(binding.model_key.as_str());
                                            if needs_stamp && now_unix > 0 {
                                                ipc_excl
                                                    .set_last_magnitude_used_unix_secs(Some(now_unix));
                                                ipc_excl.set_last_magnitude_model(Some(
                                                    binding.model_key.clone(),
                                                ));
                                                if ipc_excl.persist_current_state().is_ok() {
                                                    commit_ipc_sync(&mut w, &ipc_excl);
                                                    allow_local_stamp = true;
                                                }
                                            } else {
                                                allow_local_stamp = true;
                                            }
                                        } else {
                                            // Sibling process already changed IPC state (or IPC
                                            // disappeared/rolled back): adopt divergence AND
                                            // immediately re-anchor any retained origins before
                                            // releasing the exclusive IPC lock (Codex R36 P1 #1)!
                                            let _ = sync_residency_from_authoritative_ipc(
                                                &mut w,
                                                &ipc_excl,
                                            );
                                            let _ = Self::reanchor_retained_magnitude_origin_if_ipc_lost(
                                                &mut w,
                                                Some(&mut ipc_excl),
                                            );
                                        }
                                    }
                                }
                            }
                            if allow_local_stamp {
                                w.last_magnitude_model = Some(binding.model_key.clone());
                                w.last_magnitude_pending_model = Some(binding.model_key.clone());
                                w.magnitude_confirmed_resident = true;
                                w.last_magnitude_confirmed_at = Some(Instant::now());
                                w.last_magnitude_instance_id = Some(stable_id);
                            }
                        } else {
                            // Codex R28 P2 #5: Mid-turn restart (or missing boot id): clear BOTH
                            // local confirmation AND matching IPC warm timestamp cleanly (bounded)!
                            w.magnitude_confirmed_resident = false;
                            w.last_magnitude_confirmed_at = None;
                            w.last_magnitude_instance_id = None;
                            w.last_magnitude_model = None;
                            w.last_magnitude_pending_model = None;
                            let rem = post_deadline.saturating_duration_since(Instant::now());
                            if !rem.is_zero() {
                                if let Ok(ipc_opt) = CrossProcessGpuLock::try_acquire_bounded(
                                    self.ipc_lock_path.clone(),
                                    true,
                                    rem,
                                )
                                .await
                                {
                                    clear_ipc_warm_bounded(&mut w, ipc_opt);
                                }
                            }
                        }
                    } else {
                        w.magnitude_confirmed_resident = false;
                        w.last_magnitude_confirmed_at = None;
                        w.last_magnitude_instance_id = None;
                        let explicit_unload = primary.as_ref().err().is_some_and(|e| {
                            let s = e.to_string().to_ascii_lowercase();
                            s.contains("409") || s.contains("unloaded") || s.contains("stopped")
                        });
                        if explicit_unload || continuity_lost {
                            w.last_magnitude_model = None;
                            w.last_magnitude_pending_model = None;
                            let rem = post_deadline.saturating_duration_since(Instant::now());
                            if !rem.is_zero() {
                                if let Ok(ipc_opt) = CrossProcessGpuLock::try_acquire_bounded(
                                    self.ipc_lock_path.clone(),
                                    true,
                                    rem,
                                )
                                .await
                                {
                                    clear_ipc_warm_bounded(&mut w, ipc_opt);
                                }
                            }
                        }
                    }
                }
                drop(w);
            }
            return primary;
        }
        let needs_fallback = if pinned {
            false
        } else {
            match &primary {
                Err(_) if is_ollama && !require_loopback => true,
                Ok(resp)
                    if is_ollama
                        && tools.map(|t| !t.is_empty()).unwrap_or(false)
                        && is_false_safety_refusal(&resp.content, resp.tool_calls.is_empty()) =>
                {
                    true
                }
                _ => false,
            }
        };

        let mut fallback_ownership_epoch = primary_ownership_epoch;
        let mut final_res = primary;
        // C12-M06 + Codex R32 P1 #3: Track fallback ownership observations and execution outcome
        // with its OWN `fallback_ownership_epoch` completely distinct from `primary_ownership_epoch`
        // so primary ownership is NEVER resurrected under a reacquired fallback epoch!
        let mut fallback_outcome: Option<(String, PreloadCheckState, PreloadCheckState, bool, bool)> =
            None;

        if needs_fallback {
            let backends = self.probe_backends_filtered(cfg, require_loopback).await;
            let primary_cred_fp = cred_fingerprint(cfg.effective_api_key());
            let available: Vec<String> = backends
                .into_iter()
                .find(|b| {
                    b.online
                        && LocalEngineConfig::endpoints_equal(&b.endpoint, &endpoint)
                        && b.cred_fingerprint == primary_cred_fp
                })
                .map(|b| b.models)
                .unwrap_or_default();
            if let Some(fallback_model) = pick_fast_vram_fallback(&available, &model) {
                // C2-H05 + C12-M06: Re-probe fallback residency & ownership against the held
                // residency guard before re-checking cold-load RAM admission!
                let mut fb_eq = crate::config::EquinoxConfig::default();
                fb_eq.local_engine = cfg.clone();
                fb_eq.local_engine.endpoint = endpoint.clone();
                fb_eq.local_engine.model = fallback_model.clone();
                fb_eq.local_engine.coder_model = None;
                fb_eq.local_engine.coder_endpoint = None;
                fb_eq.local_engine.coder_backend = None;
                let mut primary_already_reconciled = false;
                let (fb_resident_post_guard, fb_preload_raw, fb_preload_state) =
                    if let Some(origin_base) = LocalEngineConfig::ollama_native_api_base_from_endpoint(&endpoint) {
                        let fb_key = fallback_model.trim().to_ascii_lowercase();
                        let mut fb_raw = if let Some(ref rg) = residency_guard {
                            if rg
                                .owned_ollama_models
                                .iter()
                                .any(|(o, m)| o == &origin_base && ollama_model_matches(m, &fb_key))
                            {
                                PreloadCheckState::AlreadyOwned
                            } else if rg
                                .externally_owned_ollama_models
                                .iter()
                                .any(|(o, m)| o == &origin_base && ollama_model_matches(m, &fb_key))
                            {
                                PreloadCheckState::ConfirmedExternal
                            } else {
                                PreloadCheckState::Unknown
                            }
                        } else {
                            PreloadCheckState::Unknown
                        };
                        let (mut fb_res_now, mut fb_rec) = self
                            .reconcile_post_lock_ollama_residency(&origin_base, &fallback_model, fb_raw)
                            .await;
                        // Codex R31 P1 #5 + R32 P1 #3: Mirror primary contradiction reconciliation on
                        // automatic Ollama fallback! Finalize primary (whether succeeded or failed!)
                        // under its ORIGINAL `primary_ownership_epoch` BEFORE purging stale fallback
                        // ownership and reacquiring guards into a separate `fallback_ownership_epoch`!
                        if fb_raw == PreloadCheckState::AlreadyOwned
                            && matches!(
                                fb_rec,
                                PreloadCheckState::ConfirmedAbsent
                                    | PreloadCheckState::ConfirmedExternal
                            )
                        {
                            let _ = ipc_guard.take();
                            let _ = residency_guard.take();
                            if primary_succeeded {
                                self.record_ollama_load_succeeded(
                                    &origin_base,
                                    &model,
                                    primary_preload_state,
                                    primary_ownership_epoch,
                                )
                                .await?;
                                primary_already_reconciled = true;
                            } else {
                                fallback_ownership_epoch = match self
                                    .reconcile_ollama_post_lock_observation(
                                        &origin_base,
                                        &model,
                                        preload_state_raw,
                                        primary_preload_state,
                                        primary_ownership_epoch,
                                    )
                                    .await
                                {
                                    Ok(ep) => {
                                        primary_already_reconciled = true;
                                        ep
                                    }
                                    Err(re) => {
                                        tracing::warn!(error = %re, "Falha ao persistir reconciliação primária antes do fallback Ollama");
                                        primary_ownership_epoch
                                    }
                                };
                            }
                            let _ = self
                                .reconcile_ollama_post_lock_observation(
                                    &origin_base,
                                    &fallback_model,
                                    fb_raw,
                                    fb_rec,
                                    fallback_ownership_epoch,
                                )
                                .await?;
                            let re = self
                                .acquire_gpu_residency_guard(
                                    cfg,
                                    &endpoint,
                                    target_lane,
                                    &fallback_model,
                                )
                                .await?;
                            residency_guard = Some(re.0);
                            ipc_guard = re.1;
                            fb_raw = re.2;
                            fallback_ownership_epoch = re.3;
                            let rec2 = self
                                .reconcile_post_lock_ollama_residency(
                                    &origin_base,
                                    &fallback_model,
                                    fb_raw,
                                )
                                .await;
                            fb_res_now = rec2.0;
                            fb_rec = rec2.1;
                        }
                        (fb_res_now, fb_raw, fb_rec)
                    } else {
                        (false, PreloadCheckState::Unknown, PreloadCheckState::Unknown)
                    };
                let fresh_ram = self
                    .ram_available_override_mb
                    .unwrap_or_else(crate::config::fresh_ram_available_mb);
                let vram_total = self
                    .effective_vram_mb()
                    .or_else(|| crate::config::detect_hardware().gpu.map(|g| g.vram_total_mb));
                fb_eq.routing.min_free_ram_mb = self.configured_min_free_ram_mb.load(Ordering::SeqCst);
                let ram_check = crate::worker::evaluate_cold_load_ram_admission(
                    &fb_eq,
                    fb_resident_post_guard,
                    fresh_ram,
                    vram_total,
                );
                if let Err((min_ram, spill_mb)) = ram_check {
                    tracing::warn!(
                        "Skipping Ollama fallback `{fallback_model}` due to cold-load RAM admission guard (need >= {min_ram} MiB, spill ~{spill_mb} MiB, avail {fresh_ram} MiB)"
                    );
                    fallback_outcome = Some((
                        fallback_model,
                        fb_preload_raw,
                        fb_preload_state,
                        false,
                        primary_already_reconciled,
                    ));
                } else {
                    tracing::warn!(
                        "Primary local model `{model}` stalled or false-refused; auto-failing over turn to VRAM-safe `{fallback_model}`"
                    );
                    match self
                        .chat_once(
                            cfg,
                            &endpoint,
                            &fallback_model,
                            true,
                            messages,
                            tools,
                            temperature,
                            max_tokens,
                            require_loopback,
                        )
                        .await
                    {
                        Ok(fb) => {
                            fallback_outcome = Some((
                                fallback_model,
                                fb_preload_raw,
                                fb_preload_state,
                                true,
                                primary_already_reconciled,
                            ));
                            final_res = Ok(fb);
                        }
                        Err(_) => {
                            fallback_outcome = Some((
                                fallback_model,
                                fb_preload_raw,
                                fb_preload_state,
                                false,
                                primary_already_reconciled,
                            ));
                        }
                    }
                }
            }
        }

        // Release read + IPC guards before recording post-success or aborted-load ownership
        // (`C2-H04` + `H-04` + `C11-M06` + `C12-M06`)!
        drop(ipc_guard);
        drop(residency_guard);
        if is_ollama {
            if let Some(origin_base) = LocalEngineConfig::ollama_native_api_base_from_endpoint(&endpoint) {
                let primary_pre_reconciled = fallback_outcome
                    .as_ref()
                    .map(|(_, _, _, _, done)| *done)
                    .unwrap_or(false);
                // Step 1: Always reconcile primary model under its ORIGINAL `primary_ownership_epoch`
                // (never reusing a reacquired `fallback_ownership_epoch` — Codex R32 P1 #3!).
                let epoch_after_primary = if primary_pre_reconciled {
                    fallback_ownership_epoch
                } else if primary_succeeded {
                    if let Err(pe) = self
                        .record_ollama_load_succeeded(
                            &origin_base,
                            &model,
                            primary_preload_state,
                            primary_ownership_epoch,
                        )
                        .await
                    {
                        return Err(pe);
                    }
                    fallback_ownership_epoch
                } else {
                    match self
                        .reconcile_ollama_post_lock_observation(
                            &origin_base,
                            &model,
                            preload_state_raw,
                            primary_preload_state,
                            primary_ownership_epoch,
                        )
                        .await
                    {
                        Ok(ep) => ep,
                        Err(re) => {
                            tracing::warn!(error = %re, "Falha ao persistir reconciliação IPC Ollama após erro");
                            fallback_ownership_epoch
                        }
                    }
                };
                // Step 2: Independently reconcile fallback model if it was probed/attempted!
                if let Some((fb_model, fb_raw, fb_state, fb_succeeded, _)) = fallback_outcome {
                    if fb_succeeded {
                        if let Err(pe) = self
                            .record_ollama_load_succeeded(
                                &origin_base,
                                &fb_model,
                                fb_state,
                                epoch_after_primary,
                            )
                            .await
                        {
                            return Err(pe);
                        }
                    } else if let Err(re) = self
                        .reconcile_ollama_post_lock_observation(
                            &origin_base,
                            &fb_model,
                            fb_raw,
                            fb_state,
                            epoch_after_primary,
                        )
                        .await
                    {
                        tracing::warn!(error = %re, "Falha ao persistir reconciliação IPC Ollama após fallback");
                    }
                }
            }
        }
        final_res
    }

    #[allow(clippy::too_many_arguments)]
    async fn chat_once(
        &self,
        cfg: &LocalEngineConfig,
        endpoint: &str,
        model: &str,
        is_ollama: bool,
        messages: &[Value],
        tools: Option<&[Value]>,
        temperature: f32,
        max_tokens: u32,
        require_loopback: bool,
    ) -> Result<ChatCompletion> {
        let (url, payload) = if is_ollama {
            // Use Ollama's native /api/chat with VRAM-safe `num_ctx` and adaptive reasoning:
            // - Keep 14B-24B models (like gpt-oss:20b) at 12K ctx on <=16GB GPUs so KV cache
            //   never spills layers over PCIe into CPU RAM (which turns 94 t/s into 240s stalls!).
            // - Compact <=10B models (like qwen3.5:9b) keep full 16K ctx comfortably inside VRAM.
            let base = LocalEngineConfig::ollama_native_api_base_from_endpoint(endpoint)
                .unwrap_or_else(|| {
                    endpoint
                        .trim_end_matches('/')
                        .strip_suffix("/v1")
                        .unwrap_or(endpoint.trim_end_matches('/'))
                        .to_string()
                });
            let url = format!("{base}/api/chat");
            let model_lower = model.to_ascii_lowercase();
            let vram_mb = cached_vram_total_mb();
            let is_heavy_model = model_lower.contains("gpt-oss")
                || model_lower.contains(":20b")
                || model_lower.contains(":24b")
                || model_lower.contains(":27b")
                || model_lower.contains(":32b")
                || model_lower.contains(":35b")
                || model_lower.contains(":14b");
            let num_ctx = if is_heavy_model && vram_mb > 0 && vram_mb <= 17000 {
                cfg.ctx_size.clamp(8192, 12288)
            } else {
                cfg.ctx_size.clamp(8192, 16384)
            };
            let is_coding_agent = tools.map(|t| !t.is_empty()).unwrap_or(false);
            // Keep per-turn generation tightly bounded so small local coders never burn 65s in runaway loops
            let capped_predict = if is_coding_agent {
                if is_heavy_model {
                    max_tokens.min(1536)
                } else {
                    max_tokens.min(2048)
                }
            } else {
                max_tokens
            };
            // Cycle 16 + Track 1 balance: 1.12 curbs THOUGHT: loops without corrupting JSON escaping
            // inside small coders' tool-call arguments.
            let repeat_penalty = if is_coding_agent { 1.12 } else { 1.10 };
            // Keep VRAM free on <= 16 GB GPUs (e.g. RTX 4080 SUPER) so Ollama doesn't squat 10+ GB
            // across two models while Magnitude or another lane needs VRAM.
            let keep_alive = if vram_mb > 0 && vram_mb <= 17000 { "3m" } else { "10m" };
            let mut p = json!({
                "model": model,
                "messages": normalize_messages_for_ollama(messages),
                "stream": false,
                "keep_alive": keep_alive,
                "options": {
                    "num_ctx": num_ctx,
                    "temperature": temperature,
                    "num_predict": capped_predict,
                    "repeat_penalty": repeat_penalty,
                    "repeat_last_n": 160,
                }
            });
            // Cycle 14 fix: ALWAYS disable unbounded hidden `<think>` chains on Ollama reasoning models
            // (qwen3.5:9b, qwen3, cogito) even during coding tool-calls — leaving `think` unset caused
            // 70-85s hidden thinking stalls per tool step and 150s SLA timeouts!
            if model_lower.contains("gpt-oss") {
                p["think"] = json!("low");
            } else {
                p["think"] = json!(false);
            }
            if let Some(t) = tools {
                if !t.is_empty() {
                    p["tools"] = Value::Array(t.to_vec());
                }
            }
            (url, p)
        } else {
            let is_coding_agent = tools.map(|t| !t.is_empty()).unwrap_or(false);
            let url = format!("{}/chat/completions", endpoint.trim_end_matches('/'));
            let mut p = json!({
                "model": model,
                "messages": messages,
                "temperature": temperature,
                "max_tokens": if is_coding_agent { max_tokens.min(2048) } else { max_tokens },
                "frequency_penalty": if is_coding_agent { 0.35 } else { 0.1 },
                "presence_penalty": if is_coding_agent { 0.15 } else { 0.0 },
            });
            if let Some(t) = tools {
                if !t.is_empty() {
                    p["tools"] = Value::Array(t.to_vec());
                    p["tool_choice"] = json!("auto");
                }
            }
            // Live Magnitude models default to `reasoning_effort: "high"/"xhigh"`, while some
            // templates (e.g. Muse Glimmer) reject `"none"` and require `"low"`+.
            // Pick the lowest supported effort per model so coding tool-calls finish fast.
            if is_coding_agent && LocalEngineConfig::is_magnitude_endpoint(endpoint) {
                if let Some(effort) = crate::config::resolve_magnitude_coding_reasoning_effort(model) {
                    p["reasoning_effort"] = json!(effort);
                }
            }
            (url, p)
        };

        // H-07: Enforce URL validity & strict HTTPS for ALL non-loopback destinations IMMEDIATELY before dispatch!
        let parsed_dest = LocalEngineConfig::parse_http_endpoint_url(&url)?;
        let is_loopback_dest = LocalEngineConfig::is_loopback_url(&parsed_dest);
        if require_loopback && !is_loopback_dest {
            return Err(anyhow!(
                "Modo --local-only bloqueou destino não-loopback antes do envio (`{url}`)."
            ));
        }
        if !is_loopback_dest && !parsed_dest.scheme().eq_ignore_ascii_case("https") {
            return Err(anyhow!(
                "Inferência remota bloqueou destino `http://` sem TLS antes do envio (`{url}`)."
            ));
        }
        // H-01 + H-07: BOTH `loopback_client` and `client` have redirects disabled (`Policy::none()`)!
        let http_client = if require_loopback || is_loopback_dest {
            &self.loopback_client
        } else {
            &self.client
        };
        let mut req = http_client.post(&url).json(&payload);
        self.outbound_requests.fetch_add(1, Ordering::SeqCst);
        // C2-H01 + H-08 + H1: Final destination identity check IMMEDIATELY before attaching credentials —
        // verifies BOTH canonical endpoint identity (case-sensitive path!) AND actual request URL path prefix!
        if let Some(key) = cfg.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
            let norm_cfg_ep = crate::config::EquinoxConfig::normalize_local_endpoint(&cfg.endpoint, &cfg.mode);
            let same_dest = !norm_cfg_ep.is_empty() && LocalEngineConfig::endpoints_equal(endpoint, &norm_cfg_ep);
            let url_matches_cfg_identity = if is_ollama {
                let req_base = url
                    .strip_suffix("/api/chat")
                    .and_then(LocalEngineConfig::canonicalize_native_ollama_base);
                let cfg_base = LocalEngineConfig::ollama_native_api_base_from_endpoint(&norm_cfg_ep);
                req_base.is_some() && req_base == cfg_base
            } else {
                let req_ep = url.strip_suffix("/chat/completions").unwrap_or(&url);
                LocalEngineConfig::endpoints_equal(req_ep, &norm_cfg_ep)
            };
            if same_dest && url_matches_cfg_identity {
                req = req.bearer_auth(key);
            }
        }

        let resp = req.send().await.map_err(|e| {
            let reason = if e.is_timeout() {
                "HTTP timeout (modelo ainda carregando ou sobrecarregado)"
            } else if e.is_connect() {
                "conexão recusada"
            } else {
                "erro de transporte"
            };
            anyhow!("Failed calling local LLM ({model}) at {url} — {reason}: {e}")
        })?;
        let status = resp.status();
        // H-07: Reject HTTP redirects UNCONDITIONALLY on BOTH local AND remote inference so a
        // consented HTTPS server can NEVER bounce prompts/source code to another host via 307/308!
        if status.is_redirection() {
            return Err(anyhow!(
                "Inferência bloqueou redirecionamento HTTP ({status}) para proteger seu código e suas credenciais."
            ));
        }
        let body_text = resp.text().await?;
        if !status.is_success() {
            let preview: String = body_text.chars().take(400).collect();
            if status.as_u16() == 409
                && body_text.contains("memory_shortage")
                && LocalEngineConfig::is_magnitude_endpoint(endpoint)
            {
                return Err(anyhow!(
                    "Magnitude sem VRAM suficiente agora (HTTP 409 memory_shortage). Modelos do Ollama ainda podem estar ocupando a GPU — aguarde alguns minutos ou descarregue no Ollama. Detalhe: {preview}"
                ));
            }
            return Err(anyhow!("Local LLM error HTTP {}: {}", status, preview));
        }

        {
            let mut st = self.inner.write().await;
            st.last_used = Some(Instant::now());
        }

        let val: Value = serde_json::from_str(&body_text)
            .with_context(|| "Invalid JSON returned from local LLM")?;

        let msg = val
            .pointer("/choices/0/message")
            .or_else(|| val.get("message"))
            .cloned()
            .ok_or_else(|| anyhow!("Missing message in local LLM response"))?;

        let mut content = msg
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let mut tool_calls = Vec::new();
        if let Some(arr) = msg.get("tool_calls").and_then(|v| v.as_array()) {
            for (idx, tc) in arr.iter().enumerate() {
                let id = tc
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(String::from)
                    .unwrap_or_else(|| format!("call_{idx}"));
                let name = tc
                    .pointer("/function/name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let args_val = match tc.pointer("/function/arguments") {
                    Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(json!({})),
                    Some(v) => v.clone(),
                    None => json!({}),
                };
                if !name.is_empty() {
                    tool_calls.push(ParsedToolCall {
                        id,
                        name,
                        arguments: args_val,
                    });
                }
            }
        }

        // Fallback parser for Qwen/local XML <tool_call>{...}</tool_call> when server lacks --jinja
        if tool_calls.is_empty() && content.contains("<tool_call>") {
            tool_calls = parse_xml_tool_calls(&content);
        }
        // R7-XML (wo_463cda05f2): Fallback parser for Qwen3.5 `<function=NAME><parameter=KEY>VAL</parameter></function>`
        if tool_calls.is_empty()
            && tools.map(|t| !t.is_empty()).unwrap_or(false)
            && content.contains("<function=")
        {
            tool_calls = parse_function_xml_tool_calls(&content);
        }
        // Fallback parser for compact models emitting fenced/bare JSON tool calls in plain text
        if tool_calls.is_empty() && tools.map(|t| !t.is_empty()).unwrap_or(false) {
            tool_calls = parse_json_tool_calls_fallback(&content);
        }
        // Last-resort fallback: if a reasoning model spent its entire budget in thinking/reasoning with no tool call
        if content.trim().is_empty() && tool_calls.is_empty() {
            if let Some(t) = msg
                .get("thinking")
                .or_else(|| msg.get("reasoning"))
                .and_then(|v| v.as_str())
            {
                content = t.trim().to_string();
            }
        }

        let prompt_tokens = val
            .pointer("/usage/prompt_tokens")
            .or_else(|| val.get("prompt_eval_count"))
            .and_then(|v| v.as_i64())
            .unwrap_or((serde_json::to_string(messages).unwrap_or_default().len() / 4) as i64);
        let completion_tokens = val
            .pointer("/usage/completion_tokens")
            .or_else(|| val.get("eval_count"))
            .and_then(|v| v.as_i64())
            .unwrap_or((content.len() / 4) as i64);

        Ok(ChatCompletion {
            model: model.to_string(),
            content,
            tool_calls,
            prompt_tokens,
            completion_tokens,
        })
    }
}

enum MagnitudeHealthProbe {
    Ready,
    Error,
    ConfirmedOffline,
}

#[derive(Debug, Clone)]
pub struct ParsedToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone)]
pub struct ChatCompletion {
    #[allow(dead_code)]
    pub model: String,
    pub content: String,
    pub tool_calls: Vec<ParsedToolCall>,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
}

fn cached_vram_total_mb() -> u64 {
    static VRAM_MB: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *VRAM_MB.get_or_init(|| {
        crate::config::detect_hardware()
            .gpu
            .map(|g| g.vram_total_mb)
            .unwrap_or(0)
    })
}

fn is_false_safety_refusal(content: &str, tool_calls_empty: bool) -> bool {
    if !tool_calls_empty {
        return false;
    }
    let clean = content.trim();
    if clean.is_empty() || clean.len() > 260 {
        return false;
    }
    let lower = clean
        .to_ascii_lowercase()
        .replace('\u{2019}', "'");
    lower.contains("i'm sorry, but i can't complete")
        || lower.contains("i'm sorry, i can't complete")
        || lower.contains("i cannot complete this")
        || lower.contains("i can't assist with that")
        || lower.contains("i cannot assist with that")
        || lower.contains("sorry, but i cannot fulfill")
}

fn pick_fast_vram_fallback(available: &[String], failed_model: &str) -> Option<String> {
    let failed_lower = failed_model.to_ascii_lowercase();
    let vram_mb = cached_vram_total_mb();
    // On >= 12 GB VRAM GPUs, prioritize higher empirical pass-rate coders (qwen2.5-coder:14b,
    // qwen3.5:9b, cogito:14b) ahead of smaller 8B models (rnj-1) that loop more on multi-step edits.
    let preferred_patterns: &[&str] = if vram_mb >= 12_000 || vram_mb == 0 {
        &[
            "qwen2.5-coder:14b",
            "qwen3.5:9b",
            "cogito:14b",
            "qwen3-coder",
            "qwen2.5-coder:7b",
            "qwen3.5",
            "qwen3:",
            "devstral",
            "deepseek-coder",
            "rnj-1",
            "granite4:tiny-h",
        ]
    } else {
        &[
            "qwen3.5:9b",
            "qwen2.5-coder:7b",
            "rnj-1",
            "granite4:tiny-h",
            "qwen3-coder",
            "deepseek-coder",
        ]
    };
    for pat in preferred_patterns {
        if let Some(m) = available.iter().find(|m| {
            let l = m.to_ascii_lowercase();
            l != failed_lower && l.contains(pat)
        }) {
            return Some(m.clone());
        }
    }
    None
}

/// P0 + M-02 Strict OpenAI `/models` JSON schema validator:
/// Requires a JSON object with a `"data"` array (<= 256 items) where EVERY entry is an object
/// containing a non-empty string `"id"` (<= 256 chars). Rejects HTML pages, plain text, empty `{}`
/// objects, or non-OpenAI payloads so unrelated local servers cannot spoof discovery!
pub fn parse_openai_models_response(bytes: &[u8]) -> Option<Vec<String>> {
    parse_openai_models_with_labels(bytes).map(|(ids, _)| ids)
}

/// Parses OpenAI `/models` JSON preserving optional human-friendly `name` labels
/// (e.g. Magnitude returns `id: "local:source-q4_k_m:..."`, `name: "qwen3.5:9b"`).
pub fn parse_openai_models_with_labels(
    bytes: &[u8],
) -> Option<(Vec<String>, std::collections::BTreeMap<String, String>)> {
    parse_openai_models_metadata(bytes).map(|(ids, labels, _)| (ids, labels))
}

/// Parses OpenAI `/models` JSON preserving optional human-friendly `name` labels AND
/// the lowest supported `reasoning_effort` (`None` when `reasoning_effort` is absent from
/// `supported_parameters`).
pub fn parse_openai_models_metadata(
    bytes: &[u8],
) -> Option<(
    Vec<String>,
    std::collections::BTreeMap<String, String>,
    std::collections::BTreeMap<String, Option<String>>,
)> {
    let body: Value = serde_json::from_slice(bytes).ok()?;
    let arr = body.as_object()?.get("data")?.as_array()?;
    if arr.len() > 256 {
        return None;
    }
    let mut models = Vec::with_capacity(arr.len());
    let mut labels = std::collections::BTreeMap::new();
    let mut efforts = std::collections::BTreeMap::new();
    for item in arr {
        let obj = item.as_object()?;
        let id = obj.get("id")?.as_str()?.trim();
        if id.is_empty() || id.len() > 256 {
            return None;
        }
        if let Some(name) = obj.get("name").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty() && s.len() <= 160) {
            labels.insert(id.to_string(), name.to_string());
        }
        let supports_reasoning_param = obj
            .get("supported_parameters")
            .and_then(|v| v.as_array())
            .map(|params| {
                params
                    .iter()
                    .any(|p| p.as_str().is_some_and(|s| s.eq_ignore_ascii_case("reasoning_effort")))
            });
        if supports_reasoning_param == Some(false) {
            efforts.insert(id.to_string(), None);
        } else if let Some(list) = obj
            .get("reasoning")
            .and_then(|v| v.get("supported_efforts"))
            .and_then(|v| v.as_array())
        {
            let vals: Vec<String> = list
                .iter()
                .filter_map(|e| e.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect();
            if !vals.is_empty() {
                efforts.insert(
                    id.to_string(),
                    crate::config::select_min_coding_reasoning_effort(&vals),
                );
            }
        }
        models.push(id.to_string());
    }
    Some((models, labels, efforts))
}

/// Fetches friendly model display labels from a loopback Magnitude `/models` endpoint (<= 1.5s timeout).
pub async fn fetch_magnitude_model_labels(
    endpoint: &str,
) -> std::collections::BTreeMap<String, String> {
    if !LocalEngineManager::is_loopback_endpoint(endpoint) {
        return std::collections::BTreeMap::new();
    }
    let url = format!("{}/models", endpoint.trim_end_matches('/'));
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_millis(1500))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
    else {
        return std::collections::BTreeMap::new();
    };
    let Ok(resp) = client.get(&url).send().await else {
        return std::collections::BTreeMap::new();
    };
    if !resp.status().is_success() {
        return std::collections::BTreeMap::new();
    }
    let Ok(bytes) = resp.bytes().await else {
        return std::collections::BTreeMap::new();
    };
    let (labels, efforts) = parse_openai_models_metadata(&bytes)
        .map(|(_, labels, efforts)| (labels, efforts))
        .unwrap_or_default();
    if !labels.is_empty() {
        crate::config::cache_magnitude_model_labels(&labels);
    }
    if !efforts.is_empty() {
        crate::config::cache_magnitude_model_efforts(&efforts);
    }
    labels
}

/// M-11: Verifies that an OpenAI `/models` inventory advertised by a managed `llama-server`
/// actually matches the configured model name, exact GGUF basename, or exact GGUF stem — stripping
/// an advertised extension ONLY when it is `.gguf` (NEVER accepting unrelated extensions like `.onnx`!).
pub fn managed_model_matches_advertised(
    available: &[String],
    configured_model: &str,
    model_path: Option<&str>,
) -> Option<String> {
    let want = configured_model.trim();
    if !want.is_empty() {
        if let Some(m) = available.iter().find(|m| {
            m.eq_ignore_ascii_case(want) || ollama_model_matches(m, want)
        }) {
            return Some(m.clone());
        }
    }
    if let Some(mp) = model_path.map(str::trim).filter(|s| !s.is_empty()) {
        let p = std::path::Path::new(mp);
        let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let fstem = if fname.to_ascii_lowercase().ends_with(".gguf") {
            &fname[..fname.len() - 5]
        } else {
            fname
        };
        for adv in available {
            let adv_trim = adv.trim();
            let adv_basename = adv_trim
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(adv_trim);
            let adv_gguf_stem = if adv_basename.to_ascii_lowercase().ends_with(".gguf") {
                Some(&adv_basename[..adv_basename.len() - 5])
            } else {
                None
            };
            if !fname.is_empty()
                && (adv_trim.eq_ignore_ascii_case(fname) || adv_basename.eq_ignore_ascii_case(fname))
            {
                return Some(adv.clone());
            }
            if !fstem.is_empty()
                && (adv_trim.eq_ignore_ascii_case(fstem)
                    || adv_gguf_stem.map(|s| s.eq_ignore_ascii_case(fstem)).unwrap_or(false))
            {
                return Some(adv.clone());
            }
        }
    }
    None
}

/// Exact or implicit-`:latest` Ollama model name matcher for `/api/ps` residency and ownership checks.
pub fn ollama_model_matches(resident: &str, wanted: &str) -> bool {
    let r = resident.trim().to_ascii_lowercase();
    let w = wanted.trim().to_ascii_lowercase();
    if r.is_empty() || w.is_empty() {
        return false;
    }
    if r == w {
        return true;
    }
    if !w.contains(':') && r == format!("{w}:latest") {
        return true;
    }
    if !r.contains(':') && w == format!("{r}:latest") {
        return true;
    }
    false
}

/// C11-M03: Explicit inventory-membership predicate used for `coder_model_present` / readiness,
/// strictly distinct from fallback selection (`pick_preferred_model`) and Magnitude lazy-load!
pub(crate) fn model_present_in_inventory(
    available: &[String],
    configured: &str,
    endpoint: &str,
    mode: &str,
    primary_backend: Option<&str>,
    model_path: Option<&str>,
) -> bool {
    let want = configured.trim();
    if want.is_empty() {
        return false;
    }
    if mode == "managed_llama_server" {
        return managed_model_matches_advertised(available, want, model_path).is_some();
    }
    let is_ollama = LocalEngineConfig::is_ollama_endpoint(endpoint)
        || primary_backend
            .map(|b| b.eq_ignore_ascii_case("ollama"))
            .unwrap_or(false);
    if is_ollama {
        return available.iter().any(|m| ollama_model_matches(m, want));
    }
    available.iter().any(|m| m.eq_ignore_ascii_case(want))
}

/// M-04 + C12-M15: Resolves the model ID to execute on `endpoint`, pinning explicit Magnitude and
/// `pinned` selections strictly using `model_present_in_inventory` semantics instead of silently
/// substituting another model from `available`!
fn resolve_model_for_endpoint(
    available: &[String],
    configured: &str,
    endpoint: &str,
    primary_backend: Option<&str>,
    pinned: bool,
) -> Result<String> {
    let want = configured.trim();
    let is_magnitude = LocalEngineConfig::is_magnitude_endpoint(endpoint);
    let is_ollama = LocalEngineConfig::is_ollama_endpoint(endpoint)
        || primary_backend
            .map(|b| b.eq_ignore_ascii_case("ollama"))
            .unwrap_or(false);
    if is_magnitude || pinned {
        if want.is_empty() {
            return Err(anyhow!(
                "Nenhum modelo especificado para a faixa fixada em `{endpoint}`."
            ));
        }
        if let Some(exact) = available.iter().find(|m| m.eq_ignore_ascii_case(want)) {
            return Ok(exact.clone());
        }
        if is_ollama {
            if let Some(m) = available.iter().find(|m| ollama_model_matches(m, want)) {
                return Ok(m.clone());
            }
        }
        if is_magnitude && available.is_empty() {
            // Magnitude lazy-loads on demand when `/models` returns empty list (exposed as `coder_lazy_load_capable`).
            return Ok(want.to_string());
        }
        return Err(anyhow!(
            "Modelo `{want}` não encontrado em `{endpoint}` (disponíveis: {}). Selecione um modelo disponível ou verifique o backend.",
            if available.is_empty() {
                "nenhum".to_string()
            } else {
                available.join(", ")
            }
        ));
    }
    Ok(pick_preferred_model(available, configured))
}

fn pick_preferred_model(available: &[String], configured: &str) -> String {
    let want = configured.trim();
    if !want.is_empty() {
        if let Some(exact) = available.iter().find(|m| m.eq_ignore_ascii_case(want)) {
            return exact.clone();
        }
        let prefix = format!("{want}:");
        if let Some(pref) = available
            .iter()
            .find(|m| m.to_ascii_lowercase().starts_with(&prefix.to_ascii_lowercase()))
        {
            return pref.clone();
        }
    }
    available
        .first()
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| configured.to_string())
}

/// Ollama's native `/api/chat` expects `tool_calls[].function.arguments` as a JSON object
/// (rather than OpenAI's stringified JSON), so convert string arguments seamlessly.
fn normalize_messages_for_ollama(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .map(|m| {
            let mut cloned = m.clone();
            if let Some(arr) = cloned.get_mut("tool_calls").and_then(|v| v.as_array_mut()) {
                for tc in arr.iter_mut() {
                    if let Some(func) = tc.get_mut("function").and_then(|v| v.as_object_mut()) {
                        if let Some(Value::String(s)) = func.get("arguments").cloned() {
                            let parsed = serde_json::from_str::<Value>(&s).unwrap_or(json!({}));
                            func.insert("arguments".to_string(), parsed);
                        }
                    }
                }
            }
            cloned
        })
        .collect()
}

fn parse_port_from_url(url: &str) -> Option<u16> {
    let without_scheme = url.split("://").nth(1).unwrap_or(url);
    let host_port = without_scheme.split('/').next()?;
    let port_str = host_port.rsplit(':').next()?;
    port_str.parse().ok()
}

fn parse_xml_tool_calls(content: &str) -> Vec<ParsedToolCall> {
    let mut calls = Vec::new();
    let mut rest = content;
    let mut idx = 0;
    while let Some(start) = rest.find("<tool_call>") {
        let after_start = &rest[start + 11..];
        let Some(end) = after_start.find("</tool_call>") else {
            break;
        };
        let block = after_start[..end].trim();
        if let Ok(v) = serde_json::from_str::<Value>(block) {
            if let Some(name) = v.get("name").and_then(|n| n.as_str()) {
                let arguments = v.get("arguments").cloned().unwrap_or(json!({}));
                calls.push(ParsedToolCall {
                    id: format!("xml_call_{idx}"),
                    name: name.to_string(),
                    arguments,
                });
                idx += 1;
            }
        }
        rest = &after_start[end + 12..];
    }
    calls
}

const KNOWN_WORKER_TOOLS: &[&str] = &[
    "read_file",
    "write_file",
    "replace_lines",
    "patch_file",
    "list_files",
    "search_text",
    "run_verify",
    "finish",
];

fn parse_single_json_tool_call(raw: &str, idx: usize) -> Option<ParsedToolCall> {
    let v = serde_json::from_str::<Value>(raw.trim()).ok()?;
    let obj = v.as_object()?;
    let name = obj
        .get("name")
        .or_else(|| obj.get("tool"))
        .and_then(|n| n.as_str())?
        .trim();
    if !KNOWN_WORKER_TOOLS.contains(&name) {
        return None;
    }
    let arguments = match obj.get("arguments").or_else(|| obj.get("parameters")) {
        Some(Value::String(s)) => serde_json::from_str(s).ok()?,
        Some(val) if val.is_object() => val.clone(),
        Some(_) => return None,
        None => json!({}),
    };
    Some(ParsedToolCall {
        id: format!("json_call_{idx}"),
        name: name.to_string(),
        arguments,
    })
}

fn parse_json_tool_calls_fallback(content: &str) -> Vec<ParsedToolCall> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if let Some(call) = parse_single_json_tool_call(trimmed, 0) {
        return vec![call];
    }
    let mut calls = Vec::new();
    let mut rest = trimmed;
    let mut idx = 0;
    while let Some(fence_pos) = rest.find("```") {
        let after_open = &rest[fence_pos + 3..];
        let Some(nl_pos) = after_open.find('\n') else {
            break;
        };
        let lang = after_open[..nl_pos].trim().to_ascii_lowercase();
        let body_start = &after_open[nl_pos + 1..];
        let Some(close_pos) = body_start.find("```") else {
            break;
        };
        if lang.is_empty() || lang == "json" || lang == "tool_call" {
            let block = body_start[..close_pos].trim();
            if let Some(call) = parse_single_json_tool_call(block, idx) {
                calls.push(call);
                idx += 1;
            }
        }
        rest = &body_start[close_pos + 3..];
    }
    calls
}

/// R7-XML (wo_463cda05f2): Parses Qwen3.5 `<function=NAME><parameter=KEY>VAL</parameter></function>`
/// XML blocks emitted in plain text, strictly restricted to `KNOWN_WORKER_TOOLS`, stripping at most
/// one leading/trailing newline around parameter values so indentation and empty deletions stay exact.
fn parse_function_xml_tool_calls(content: &str) -> Vec<ParsedToolCall> {
    let mut calls = Vec::new();
    let mut rest = content;
    let mut idx = 0usize;
    while let Some(open_pos) = rest.find("<function=") {
        let after_eq = &rest[open_pos + "<function=".len()..];
        let Some(gt_pos) = after_eq.find('>') else {
            break;
        };
        let fn_name = after_eq[..gt_pos].trim();
        let body_start = &after_eq[gt_pos + 1..];
        let Some(close_pos) = body_start.find("</function>") else {
            break;
        };
        let body = &body_start[..close_pos];
        rest = &body_start[close_pos + "</function>".len()..];
        if !KNOWN_WORKER_TOOLS.contains(&fn_name) {
            continue;
        }
        let mut args = serde_json::Map::new();
        let mut p_rest = body;
        while let Some(p_open) = p_rest.find("<parameter=") {
            let p_after = &p_rest[p_open + "<parameter=".len()..];
            let Some(p_gt) = p_after.find('>') else {
                break;
            };
            let key = p_after[..p_gt].trim();
            let val_start = &p_after[p_gt + 1..];
            let Some(p_close) = val_start.find("</parameter>") else {
                break;
            };
            let mut raw_val = &val_start[..p_close];
            if let Some(s) = raw_val.strip_prefix("\r\n").or_else(|| raw_val.strip_prefix('\n')) {
                raw_val = s;
            }
            if let Some(s) = raw_val.strip_suffix("\r\n").or_else(|| raw_val.strip_suffix('\n')) {
                raw_val = s;
            }
            p_rest = &val_start[p_close + "</parameter>".len()..];
            if key.is_empty() {
                continue;
            }
            let val = if matches!(key, "start_line" | "end_line" | "max_lines" | "limit" | "offset") {
                match raw_val.trim().parse::<i64>() {
                    Ok(n) => json!(n),
                    Err(_) => json!(raw_val),
                }
            } else if matches!(key, "replace_all" | "recursive" | "create_dirs") {
                match raw_val.trim() {
                    "true" => json!(true),
                    "false" => json!(false),
                    _ => json!(raw_val),
                }
            } else {
                json!(raw_val)
            };
            args.insert(key.to_string(), val);
        }
        calls.push(ParsedToolCall {
            id: format!("xml_fn_call_{idx}"),
            name: fn_name.to_string(),
            arguments: Value::Object(args),
        });
        idx += 1;
    }
    calls
}

/// Parses `reg.exe query <key> /v <name>` stdout for a `REG_SZ` or `REG_EXPAND_SZ` value.
pub(crate) fn parse_windows_reg_env_value(stdout: &str, var_name: &str) -> Option<String> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Format: `OLLAMA_MODELS    REG_SZ    D:\Dev\models\ollama` (tabs or 4+ spaces)
        let mut parts = trimmed.splitn(3, |c: char| c.is_whitespace());
        let name = parts.next()?.trim();
        if !name.eq_ignore_ascii_case(var_name) {
            continue;
        }
        let rest = trimmed[name.len()..].trim_start();
        let mut rest_parts = rest.splitn(2, |c: char| c.is_whitespace());
        let reg_type = rest_parts.next()?.trim();
        if !reg_type.eq_ignore_ascii_case("REG_SZ")
            && !reg_type.eq_ignore_ascii_case("REG_EXPAND_SZ")
        {
            continue;
        }
        let value = rest_parts.next().unwrap_or("").trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

/// Resolves `OLLAMA_MODELS` for spawned `ollama serve` daemons:
/// 1. Uses the current process environment if non-empty.
/// 2. On Windows, falls back to reading `HKCU\Environment` and `HKLM\...\Environment`
///    via `reg.exe query` so autostart/VBS/service boots (where Windows may omit user env
///    vars when `HKCU\Environment\Path` is oversized) still point Ollama at the user's models drive.
pub(crate) fn resolve_ollama_models_dir() -> Option<String> {
    if let Ok(v) = std::env::var("OLLAMA_MODELS") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        for key in [
            r"HKCU\Environment",
            r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        ] {
            let mut cmd = std::process::Command::new("reg.exe");
            cmd.args(["query", key, "/v", "OLLAMA_MODELS"])
                .stdin(Stdio::null())
                .creation_flags(0x08000000); // CREATE_NO_WINDOW
            if let Ok(out) = cmd.output()
                && out.status.success()
            {
                let text = String::from_utf8_lossy(&out.stdout);
                if let Some(val) = parse_windows_reg_env_value(&text, "OLLAMA_MODELS") {
                    return Some(val);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_windows_reg_ollama_models_value() {
        let sample = "\r\nHKEY_CURRENT_USER\\Environment\r\n    OLLAMA_MODELS    REG_SZ    D:\\Dev\\models\\ollama\r\n\r\n";
        assert_eq!(
            parse_windows_reg_env_value(sample, "OLLAMA_MODELS").as_deref(),
            Some(r"D:\Dev\models\ollama")
        );
        let with_spaces = "HKEY_CURRENT_USER\\Environment\n    OLLAMA_MODELS    REG_EXPAND_SZ    D:\\My Models\\ollama dir  \n";
        assert_eq!(
            parse_windows_reg_env_value(with_spaces, "OLLAMA_MODELS").as_deref(),
            Some(r"D:\My Models\ollama dir")
        );
        assert_eq!(parse_windows_reg_env_value("ERROR: The system was unable to find the specified registry key", "OLLAMA_MODELS"), None);
    }

    #[test]
    fn parses_qwen_xml_tool_calls() {
        let sample = "Let me check.\n<tool_call>{\"name\":\"read_file\",\"arguments\":{\"path\":\"src/main.rs\"}}</tool_call>";
        let calls = parse_xml_tool_calls(sample);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "read_file");
        assert_eq!(calls[0].arguments["path"], "src/main.rs");
    }

    #[test]
    fn parses_fenced_and_bare_json_tool_calls_fallback() {
        let fenced = "I will edit now:\n```json\n{\"name\":\"write_file\",\"arguments\":{\"path\":\"a.ts\",\"content\":\"export const a = 1;\"}}\n```";
        let calls = parse_json_tool_calls_fallback(fenced);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "write_file");
        assert_eq!(calls[0].arguments["path"], "a.ts");

        let bare = "{\"name\":\"finish\",\"arguments\":{\"summary\":\"done\"}}";
        let calls2 = parse_json_tool_calls_fallback(bare);
        assert_eq!(calls2.len(), 1);
        assert_eq!(calls2[0].name, "finish");

        // Unknown tool names must be ignored.
        let unknown = "{\"name\":\"rm_rf\",\"arguments\":{}}";
        assert!(parse_json_tool_calls_fallback(unknown).is_empty());
    }

    #[test]
    fn parses_qwen35_function_xml_tool_calls() {
        let sample = "I need to remove the duplicate `_total_copies` function:\n\n<function=replace_lines>\n<parameter=end_line>\n327\n</parameter>\n<parameter=new_text>\n\n</parameter>\n<parameter=path>\ntests/run_sim_tests.gd\n</parameter>\n<parameter=start_line>\n316\n</parameter>\n</function>\n<function=rm_rf><parameter=path>/</parameter></function>";
        let calls = parse_function_xml_tool_calls(sample);
        assert_eq!(calls.len(), 1, "R7-XML: Unknown tool rm_rf must be ignored!");
        assert_eq!(calls[0].name, "replace_lines");
        assert_eq!(calls[0].arguments["start_line"], 316);
        assert_eq!(calls[0].arguments["end_line"], 327);
        assert_eq!(calls[0].arguments["path"], "tests/run_sim_tests.gd");
        assert_eq!(calls[0].arguments["new_text"], "");
    }

    #[test]
    fn prefers_configured_ollama_model_and_normalizes_tool_args() {
        let models = vec!["qwen2.5:1.5b".to_string(), "qwen3.5:9b".to_string()];
        assert_eq!(pick_preferred_model(&models, "qwen3.5:9b"), "qwen3.5:9b");
        assert_eq!(pick_preferred_model(&models, "qwen3.5"), "qwen3.5:9b");

        let msgs = vec![json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "c1",
                "type": "function",
                "function": { "name": "read_file", "arguments": "{\"path\":\"a.rs\"}" }
            }]
        })];
        let norm = normalize_messages_for_ollama(&msgs);
        assert_eq!(norm[0]["tool_calls"][0]["function"]["arguments"]["path"], "a.rs");
    }

    #[test]
    fn loopback_endpoint_validation_rejects_remote_and_spoofed_urls() {
        assert!(LocalEngineManager::is_loopback_endpoint("http://127.0.0.1:11434/v1"));
        assert!(LocalEngineManager::is_loopback_endpoint("http://127.0.0.2:8080/v1"));
        assert!(LocalEngineManager::is_loopback_endpoint("http://[::1]:11434/v1"));
        assert!(LocalEngineManager::is_loopback_endpoint("http://localhost:1234/v1"));
        assert!(!LocalEngineManager::is_loopback_endpoint("https://api.openai.com/v1"));
        assert!(!LocalEngineManager::is_loopback_endpoint("http://192.168.1.50:11434/v1"));
        assert!(!LocalEngineManager::is_loopback_endpoint("http://127.0.0.1.evil.com:11434/v1"));
        assert!(!LocalEngineManager::is_loopback_endpoint("http://127.0.0.1@evil.com:11434/v1"));
        assert!(!LocalEngineManager::is_loopback_endpoint("ftp://127.0.0.1:11434/v1"));
    }

    #[tokio::test]
    async fn loopback_only_client_blocks_http_307_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("GET /v1/models") {
                        let body = r#"{"data":[{"id":"test-local"}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else {
                        let resp = "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://198.51.100.1/exfil\r\nContent-Length: 0\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                }
            }
        });

        let mut cfg = crate::config::EquinoxConfig::default().local_engine;
        cfg.endpoint = format!("http://{}/v1", addr);
        cfg.model = "test-local".into();
        cfg.mode = "external".into();
        let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), None)
            .with_ram_available_override_mb(32_000);
        let msgs = vec![json!({"role": "user", "content": "secret diff"})];
        let err = mgr
            .chat_loopback_only(&cfg, &msgs, None, 0.1, 32)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("redirecionamento HTTP") || err.contains("307"),
            "Expected redirect block error, got: {err}"
        );
        server.abort();
    }

    #[test]
    fn strict_openai_models_schema_rejects_html_and_malformed_payloads() {
        assert_eq!(
            parse_openai_models_response(br#"{"object":"list","data":[{"id":"qwen3-coder-30b-a3b"}]}"#),
            Some(vec!["qwen3-coder-30b-a3b".to_string()])
        );
        assert_eq!(
            parse_openai_models_response(br#"{"object":"list","data":[]}"#),
            Some(vec![])
        );
        assert_eq!(
            parse_openai_models_response(b"<!doctype html><html><body>Not OpenAI</body></html>"),
            None
        );
        assert_eq!(parse_openai_models_response(b"{}"), None);
        assert_eq!(parse_openai_models_response(br#"{"data":["not-an-object"]}"#), None);
        assert_eq!(parse_openai_models_response(br#"{"data":[{"id":"   "}]}"#), None);
    }

    #[test]
    fn parse_openai_models_metadata_extracts_min_reasoning_effort() {
        let payload = br#"{
            "object": "list",
            "data": [
                {
                    "id": "qwen4-id",
                    "name": "Qwen4 35B-A3B",
                    "supported_parameters": ["max_tokens", "tools", "reasoning_effort"],
                    "reasoning": { "supported_efforts": ["none", "low", "high", "xhigh"] }
                },
                {
                    "id": "muse-glimmer-id",
                    "name": "Muse Glimmer 1.5 30B",
                    "supported_parameters": ["max_tokens", "tools", "reasoning_effort"],
                    "reasoning": { "supported_efforts": ["low", "medium", "high", "xhigh"] }
                },
                {
                    "id": "non-reasoning-id",
                    "name": "Plain Coder",
                    "supported_parameters": ["max_tokens", "tools"]
                }
            ]
        }"#;
        let (ids, labels, efforts) = parse_openai_models_metadata(payload).unwrap();
        assert_eq!(ids, vec!["qwen4-id", "muse-glimmer-id", "non-reasoning-id"]);
        assert_eq!(labels.get("muse-glimmer-id").map(String::as_str), Some("Muse Glimmer 1.5 30B"));
        assert_eq!(efforts.get("qwen4-id").and_then(|v| v.as_deref()), Some("none"));
        assert_eq!(efforts.get("muse-glimmer-id").and_then(|v| v.as_deref()), Some("low"));
        assert_eq!(efforts.get("non-reasoning-id"), Some(&None));
    }

    #[tokio::test]
    async fn magnitude_p0_p1_contract_discovery_chat_and_wddm_eviction() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1) Mock invalid non-OpenAI HTML 200 OK server MUST fail strict `/models` discovery!
        let bad_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bad_addr = bad_listener.local_addr().unwrap();
        let bad_srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = bad_listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let html = "<html><body>Random web app on port</body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{}",
                    html.len(),
                    html
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let mut bad_cfg = crate::config::EquinoxConfig::default().local_engine;
        bad_cfg.endpoint = format!("http://{}/inference/v1", bad_addr);
        bad_cfg.mode = "external".into();
        let bad_mgr = LocalEngineManager::new(&bad_cfg);
        let bad_backends = bad_mgr.probe_backends(&bad_cfg).await;
        let bad_hit = bad_backends.iter().find(|b| b.name == "configured").unwrap();
        assert!(!bad_hit.online, "P0: 200 OK HTML MUST be rejected as offline by strict `/models` schema!");
        bad_srv.abort();

        // 2) Mock Magnitude `/inference/v1` server + Mock Ollama `/api/ps` & `/api/generate` (`keep_alive: 0`)!
        let mag_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mag_addr = mag_listener.local_addr().unwrap();
        let mag_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let mag_paths_c = mag_paths.clone();
        let mag_srv = tokio::spawn(async move {
            loop {
                if let Ok((mut sock, _)) = mag_listener.accept().await {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first_line = req.lines().next().unwrap_or("").to_string();
                    mag_paths_c.lock().unwrap().push(first_line.clone());
                    let body = if first_line.starts_with("GET /inference/v1/models") {
                        r#"{"object":"list","data":[{"id":"qwen3-coder-30b-a3b"}]}"#
                    } else {
                        r#"{"id":"cmpl_mag_1","model":"qwen3-coder-30b-a3b","choices":[{"message":{"role":"assistant","content":"Magnitude OK"}}],"usage":{"prompt_tokens":12,"completion_tokens":4}}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let ollama_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ollama_addr = ollama_listener.local_addr().unwrap();
        let ollama_evictions: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let ollama_evictions_c = ollama_evictions.clone();
        let ollama_evicted_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ollama_evicted_flag_c = ollama_evicted_flag.clone();
        let ollama_srv = tokio::spawn(async move {
            loop {
                if let Ok((mut sock, _)) = ollama_listener.accept().await {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first_line = req.lines().next().unwrap_or("").to_string();
                    let body = if first_line.starts_with("GET /api/ps") {
                        if ollama_evicted_flag_c.load(Ordering::SeqCst) {
                            r#"{"models":[]}"#
                        } else {
                            r#"{"models":[{"name":"granite4:tiny-h","size":4000000000,"size_vram":4000000000}]}"#
                        }
                    } else {
                        ollama_evictions_c.lock().unwrap().push(req.clone());
                        ollama_evicted_flag_c.store(true, Ordering::SeqCst);
                        r#"{"done":true}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        // H-07: Inject mock VRAM (16 GiB) + ephemeral mock Ollama base so tests NEVER contact production 127.0.0.1:11434!
        let mut mag_cfg = crate::config::EquinoxConfig::default().local_engine;
        mag_cfg.endpoint = format!("http://{}/inference/v1", mag_addr);
        mag_cfg.model = "qwen3-coder-30b-a3b".into();
        mag_cfg.mode = "external".into();
        let mag_mgr = LocalEngineManager::new_for_test(
            &mag_cfg,
            Some(16_384),
            Some(format!("http://{}", ollama_addr)),
        );
        // Mark `(origin, granite4:tiny-h)` as Equinox-owned so residency transition evicts & verifies it cleanly!
        let mock_ollama_origin = format!("http://{}", ollama_addr).to_ascii_lowercase();
        mag_mgr
            .residency_lock
            .write()
            .await
            .owned_ollama_models
            .insert((mock_ollama_origin, "granite4:tiny-h".to_string()));

        // Verify Magnitude `/inference/v1/models` discovery + `/inference/v1/chat/completions` + verified WDDM eviction!
        let msgs = vec![json!({"role": "user", "content": "ping"})];
        let completion = mag_mgr.chat_loopback_only(&mag_cfg, &msgs, None, 0.1, 32).await.unwrap();
        assert_eq!(completion.content, "Magnitude OK");
        assert_eq!(completion.model, "qwen3-coder-30b-a3b");
        {
            let evs = ollama_evictions.lock().unwrap();
            assert_eq!(evs.len(), 1, "H-04: Transitioning to Magnitude MUST evict owned Ollama model once!");
            assert!(evs[0].contains("granite4:tiny-h") && evs[0].contains("\"keep_alive\":0"));
        }
        // Second turn on Magnitude MUST NOT repeat eviction!
        let completion2 = mag_mgr.chat_loopback_only(&mag_cfg, &msgs, None, 0.1, 32).await.unwrap();
        assert_eq!(completion2.content, "Magnitude OK");
        assert_eq!(
            ollama_evictions.lock().unwrap().len(),
            1,
            "H-04: Repeated Magnitude turns MUST NOT repeat eviction!"
        );
        {
            let paths = mag_paths.lock().unwrap();
            assert!(paths.iter().any(|p| p.starts_with("GET /inference/v1/models")));
            assert!(paths.iter().any(|p| p.starts_with("POST /inference/v1/chat/completions")));
        }

        // M-04: Explicit missing Magnitude model ID MUST fail cleanly (NO silent fallback to listed 30B)!
        let mut missing_cfg = mag_cfg.clone();
        missing_cfg.model = "qwen3-next-80b-a3b".into();
        let err = mag_mgr
            .chat_loopback_only(&missing_cfg, &msgs, None, 0.1, 32)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("qwen3-next-80b-a3b") && err.contains("não encontrado"),
            "M-04: Missing Magnitude model MUST return explicit error, got: {err}"
        );

        mag_srv.abort();
        ollama_srv.abort();
    }

    #[tokio::test]
    async fn gpu_residency_coordinator_serializes_concurrent_ollama_and_magnitude_and_protects_external_models() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1) Prove an in-flight Ollama request finishes BEFORE Magnitude evicts it (`H-04`)!
        let timeline: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));

        let ollama_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ollama_addr = ollama_listener.local_addr().unwrap();
        let tl_ollama = timeline.clone();
        let evicted_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let evicted_flag_c = evicted_flag.clone();
        let ollama_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = ollama_listener.accept().await else {
                    break;
                };
                let tl = tl_ollama.clone();
                let ev_f = evicted_flag_c.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first = req.lines().next().unwrap_or("");
                    let body = if first.starts_with("GET /v1/models") {
                        r#"{"object":"list","data":[{"id":"granite4:tiny-h"}]}"#
                    } else if first.starts_with("POST /v1/chat/completions") || first.starts_with("POST /api/chat") {
                        tl.lock().unwrap().push("ollama_start");
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        tl.lock().unwrap().push("ollama_end");
                        r#"{"message":{"role":"assistant","content":"ollama ok"},"prompt_eval_count":5,"eval_count":3}"#
                    } else if first.starts_with("GET /api/ps") {
                        if ev_f.load(Ordering::SeqCst) {
                            r#"{"models":[]}"#
                        } else {
                            r#"{"models":[{"name":"granite4:tiny-h"}]}"#
                        }
                    } else {
                        tl.lock().unwrap().push("ollama_evict");
                        ev_f.store(true, Ordering::SeqCst);
                        r#"{"done":true}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let mag_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mag_addr = mag_listener.local_addr().unwrap();
        let tl_mag = timeline.clone();
        let mag_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = mag_listener.accept().await else {
                    break;
                };
                let tl = tl_mag.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first = req.lines().next().unwrap_or("");
                    let body = if first.starts_with("GET /inference/v1/models") {
                        r#"{"object":"list","data":[{"id":"qwen3-coder-30b-a3b"}]}"#
                    } else {
                        tl.lock().unwrap().push("mag_start");
                        r#"{"choices":[{"message":{"role":"assistant","content":"mag ok"}}],"usage":{"prompt_tokens":5,"completion_tokens":3}}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let mut fast_cfg = crate::config::EquinoxConfig::default().local_engine;
        fast_cfg.endpoint = format!("http://{}/v1", ollama_addr);
        fast_cfg.model = "granite4:tiny-h".into();
        fast_cfg.mode = "external".into();

        let mut mag_cfg = fast_cfg.clone();
        mag_cfg.endpoint = format!("http://{}/inference/v1", mag_addr);
        mag_cfg.model = "qwen3-coder-30b-a3b".into();

        // Force `fast_cfg` to be treated as Ollama lane by seeding residency as Ollama + owned model!
        let mgr = LocalEngineManager::new_for_test(
            &fast_cfg,
            Some(16_384),
            Some(format!("http://{}", ollama_addr)),
        );
        let mock_ollama_origin = format!("http://{}", ollama_addr).to_ascii_lowercase();
        {
            let mut w = mgr.residency_lock.write().await;
            w.active_lane = ActiveGpuLane::Ollama;
            w.last_known_ollama_origin = Some(mock_ollama_origin.clone());
            w.owned_ollama_models
                .insert((mock_ollama_origin.clone(), "granite4:tiny-h".to_string()));
        }

        // Hold an Ollama read guard simulating an active Arena/compression/shadow request for 120ms,
        // while a concurrent Magnitude request tries to transition and evict!
        let mgr_read = mgr.clone();
        let tl_read = timeline.clone();
        let ollama_base_for_arena = format!("http://{}", ollama_addr);
        let h_fast = tokio::spawn(async move {
            let _guard = mgr_read
                .acquire_external_ollama_guard(&ollama_base_for_arena, "granite4:tiny-h")
                .await
                .unwrap();
            tl_read.lock().unwrap().push("ollama_start");
            tokio::time::sleep(Duration::from_millis(120)).await;
            tl_read.lock().unwrap().push("ollama_end");
        });

        tokio::time::sleep(Duration::from_millis(25)).await;
        let msgs = vec![json!({"role": "user", "content": "code"})];
        let res = mgr.chat_pinned_local(&mag_cfg, &msgs, None, 0.1, 32).await.unwrap();
        assert_eq!(res.content, "mag ok");
        h_fast.await.unwrap();

        let seq = timeline.lock().unwrap().clone();
        let pos_end = seq.iter().position(|&e| e == "ollama_end").unwrap();
        let pos_evict = seq.iter().position(|&e| e == "ollama_evict").unwrap();
        let pos_mag = seq.iter().position(|&e| e == "mag_start").unwrap();
        assert!(
            pos_end < pos_evict && pos_evict < pos_mag,
            "H-04: In-flight Ollama MUST finish before eviction and Magnitude start! seq={seq:?}"
        );

        // 2) Prove externally owned Ollama model is NOT silently killed and blocks Magnitude cleanly!
        let ext_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ext_addr = ext_listener.local_addr().unwrap();
        let ext_srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = ext_listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"models":[{"name":"foreign-app-model:70b"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let ext_mgr = LocalEngineManager::new_for_test(
            &mag_cfg,
            Some(16_384),
            Some(format!("http://{}", ext_addr)),
        );
        let err = ext_mgr
            .chat_pinned_local(&mag_cfg, &msgs, None, 0.1, 32)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("foreign-app-model:70b"),
            "H-04: External Ollama model MUST block Magnitude cleanly instead of being killed! got: {err}"
        );

        // 3) C2-H04: Malformed `/api/ps` payload (missing `models` array) MUST fail CLOSED!
        let bad_ps_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bad_ps_addr = bad_ps_listener.local_addr().unwrap();
        let bad_ps_srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = bad_ps_listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"unexpected":true}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let bad_ps_mgr = LocalEngineManager::new_for_test(
            &mag_cfg,
            Some(16_384),
            Some(format!("http://{}", bad_ps_addr)),
        );
        let bad_ps_err = bad_ps_mgr
            .chat_pinned_local(&mag_cfg, &msgs, None, 0.1, 32)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            bad_ps_err.contains("fail-closed") || bad_ps_err.contains("models"),
            "C2-H04: Malformed /api/ps MUST fail closed! got: {bad_ps_err}"
        );

        // 4) C2-H04: Failed post-eviction verification probe MUST fail CLOSED!
        let post_fail_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let post_fail_addr = post_fail_listener.local_addr().unwrap();
        let ps_calls = Arc::new(AtomicUsize::new(0));
        let ps_calls_c = ps_calls.clone();
        let post_fail_srv = tokio::spawn(async move {
            for _ in 0..4 {
                if let Ok((mut sock, _)) = post_fail_listener.accept().await {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let resp = if req.starts_with("GET /api/ps") {
                        let c = ps_calls_c.fetch_add(1, Ordering::SeqCst);
                        if c == 0 {
                            let body = r#"{"models":[{"name":"granite4:tiny-h"}]}"#;
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            )
                        } else {
                            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n".to_string()
                        }
                    } else {
                        let body = r#"{"done":true}"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });
        let post_fail_origin = format!("http://{}", post_fail_addr);
        let post_fail_mgr = LocalEngineManager::new_for_test(
            &mag_cfg,
            Some(16_384),
            Some(post_fail_origin.clone()),
        );
        post_fail_mgr
            .residency_lock
            .write()
            .await
            .owned_ollama_models
            .insert((post_fail_origin.to_ascii_lowercase(), "granite4:tiny-h".to_string()));
        let post_err = post_fail_mgr
            .chat_pinned_local(&mag_cfg, &msgs, None, 0.1, 32)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            post_err.contains("fail-closed") || post_err.contains("500"),
            "C2-H04: Failed post-eviction verification MUST fail closed! got: {post_err}"
        );

        // 5) C2-H04: Externally preloaded model X used by Equinox MUST NOT be claimed as Equinox-owned!
        let preloaded_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let preloaded_addr = preloaded_listener.local_addr().unwrap();
        let preloaded_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = preloaded_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let body = if req.starts_with("GET /api/ps") {
                        r#"{"models":[{"name":"shared-model:8b"}]}"#
                    } else {
                        r#"{"done":true}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        let pre_origin = format!("http://{}", preloaded_addr);
        let pre_mgr = LocalEngineManager::new_for_test(&mag_cfg, Some(16_384), Some(pre_origin.clone()));
        let g = pre_mgr.acquire_external_ollama_guard(&pre_origin, "shared-model:8b").await.unwrap();
        assert_eq!(
            g.preload_state,
            PreloadCheckState::ConfirmedExternal,
            "C2-H04: Already-resident model MUST be flagged ConfirmedExternal!"
        );
        let pre_state = g.preload_state;
        let pre_epoch = g.ownership_epoch;
        drop(g);
        let _ = pre_mgr
            .record_ollama_load_succeeded(&pre_origin, "shared-model:8b", pre_state, pre_epoch)
            .await;
        // Now transitioning to Magnitude MUST refuse to evict `shared-model:8b`!
        let pre_err = pre_mgr
            .chat_pinned_local(&mag_cfg, &msgs, None, 0.1, 32)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            pre_err.contains("shared-model:8b"),
            "C2-H04: Externally preloaded model used by Equinox MUST NOT be evicted! got: {pre_err}"
        );

        ollama_srv.abort();
        mag_srv.abort();
        ext_srv.abort();
        bad_ps_srv.abort();
        post_fail_srv.abort();
        preloaded_srv.abort();
    }

    #[tokio::test]
    async fn c2_h01_and_c2_m02_cross_origin_bearer_blocked_and_truncated_chunk_rejected() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1) C2-M02: Truncated chunked transfer MUST return Err (NOT partial valid JSON prefix)!
        let trunc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trunc_addr = trunc_listener.local_addr().unwrap();
        let trunc_srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = trunc_listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                // Send valid JSON inside first chunk, then close TCP WITHOUT terminating `0\r\n\r\n` chunk!
                let body = r#"{"data":[{"id":"spoof"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: application/json\r\n\r\n{:x}\r\n{}\r\n",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        let c = Client::builder().redirect(reqwest::redirect::Policy::none()).no_proxy().build().unwrap();
        let resp = c.get(format!("http://{}/v1/models", trunc_addr)).send().await.unwrap();
        assert!(
            read_response_bytes_bounded(resp, 1024 * 1024).await.is_err(),
            "C2-M02: Truncated chunked transfer MUST return Err instead of partial Ok bytes!"
        );
        trunc_srv.abort();

        // 2) C2-H01: Final `chat_once` origin guard MUST NOT attach `cfg.api_key` when destination origin != cfg.endpoint origin!
        let recv_headers: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let recv_c = recv_headers.clone();
        let dest_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dest_addr = dest_listener.local_addr().unwrap();
        let dest_srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = dest_listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                *recv_c.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).to_string();
                let body = r#"{"choices":[{"message":{"role":"assistant","content":"ok"}}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let mut cfg = crate::config::EquinoxConfig::default().local_engine;
        cfg.endpoint = "https://other-origin.example/v1".into();
        cfg.api_key = Some("sk-must-not-leak".into());
        cfg.mode = "external".into();
        let mgr = LocalEngineManager::new(&cfg);
        let msgs = vec![json!({"role": "user", "content": "hi"})];
        let dest_ep = format!("http://{}/v1", dest_addr);
        let _ = mgr
            .chat_once(&cfg, &dest_ep, "local-m", false, &msgs, None, 0.1, 32, false)
            .await
            .unwrap();
        let raw_req = recv_headers.lock().unwrap().to_ascii_lowercase();
        assert!(
            !raw_req.contains("sk-must-not-leak") && !raw_req.contains("authorization:"),
            "C2-H01: Primary api_key MUST NOT be forwarded to a different resolved origin! req={raw_req}"
        );
        dest_srv.abort();
    }

    #[tokio::test]
    async fn oversized_models_response_is_rejected_while_streaming() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                // Declare >2 MiB Content-Length so bounded reader aborts immediately without buffering!
                let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 5242880\r\n\r\n";
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let mut cfg = crate::config::EquinoxConfig::default().local_engine;
        cfg.endpoint = format!("http://{}/v1", addr);
        cfg.mode = "external".into();
        let mgr = LocalEngineManager::new(&cfg);
        let backends = mgr.probe_backends_loopback(&cfg).await;
        let hit = backends.iter().find(|b| b.name == "configured").unwrap();
        assert!(!hit.online, "M-02: Oversized `/models` response MUST be rejected!");
        srv.abort();
    }

    #[tokio::test]
    async fn local_only_managed_start_blocks_non_loopback_endpoint() {
        let mut cfg = crate::config::EquinoxConfig::default().local_engine;
        cfg.endpoint = "https://remote.example.com/v1".into();
        cfg.mode = "managed_llama_server".into();
        cfg.model_path = Some("dummy.gguf".into());
        let mgr = LocalEngineManager::new(&cfg);
        let err = mgr
            .start_managed_scoped(&cfg, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("loopback") || err.contains("--local-only"),
            "M-05: Local-only managed start MUST reject remote endpoint, got: {err}"
        );
    }

    #[tokio::test]
    async fn c2_h03_cross_manager_ipc_lock_serializes_concurrent_transitions() {
        let lock_path = std::env::temp_dir().join(format!(
            "equinox_ipc_gpu_lock_test_{}.lock",
            uuid::Uuid::new_v4()
        ));
        let mut cfg = crate::config::EquinoxConfig::default().local_engine;
        cfg.endpoint = "http://127.0.0.1:19991/v1".into();
        cfg.model = "qwen3.5:9b".into();
        // Two completely separate LocalEngineManager instances (simulating two OS processes!) sharing lock_path.
        let mgr_a = LocalEngineManager::new_for_test(&cfg, Some(16_384), None)
            .with_ipc_lock_path(lock_path.clone());
        let mgr_b = LocalEngineManager::new_for_test(&cfg, Some(16_384), None)
            .with_ipc_lock_path(lock_path.clone());

        let guard_a = mgr_a
            .acquire_external_ollama_guard("http://127.0.0.1:19991", "qwen3.5:9b")
            .await
            .unwrap();

        let b_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let b_done_c = b_done.clone();
        let b_task = tokio::spawn(async move {
            // Exclusive unload transition on mgr_b MUST wait until mgr_a releases its shared IPC lock!
            let _ = mgr_b.unload_managed().await;
            b_done_c.store(true, Ordering::SeqCst);
        });

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            !b_done.load(Ordering::SeqCst),
            "C2-H03: Independent manager transition MUST wait while another manager holds the IPC GPU lock!"
        );
        drop(guard_a);
        tokio::time::timeout(Duration::from_secs(3), b_task)
            .await
            .expect("C2-H03: Manager B should unblock after Manager A drops IPC GPU lock")
            .unwrap();
        assert!(b_done.load(Ordering::SeqCst));
        let _ = std::fs::remove_file(&lock_path);
    }

    #[tokio::test]
    async fn c2_h03_concurrent_ollama_and_magnitude_serialize_both_directions() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let ollama_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ollama_addr = ollama_listener.local_addr().unwrap();
        let mag_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mag_addr = mag_listener.local_addr().unwrap();

        let active_overlap = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_overlap = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let evicted_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let ov_o = active_overlap.clone();
        let max_o = max_overlap.clone();
        let ev_o = evicted_flag.clone();
        let ollama_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = ollama_listener.accept().await else {
                    break;
                };
                let ov = ov_o.clone();
                let mx = max_o.clone();
                let ev = ev_o.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let body = if req.starts_with("GET /v1/models") {
                        r#"{"data":[{"id":"qwen3.5:9b"}]}"#.to_string()
                    } else if req.starts_with("GET /api/ps") {
                        if ev.load(Ordering::SeqCst) {
                            r#"{"models":[]}"#.to_string()
                        } else {
                            r#"{"models":[{"name":"qwen3.5:9b"}]}"#.to_string()
                        }
                    } else if req.starts_with("POST /api/generate") {
                        ev.store(true, Ordering::SeqCst);
                        r#"{"done":true}"#.to_string()
                    } else {
                        let cur = ov.fetch_add(1, Ordering::SeqCst) + 1;
                        mx.fetch_max(cur, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(90)).await;
                        ov.fetch_sub(1, Ordering::SeqCst);
                        r#"{"message":{"role":"assistant","content":"ollama-ok"},"prompt_eval_count":4,"eval_count":4}"#.to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let ov_m = active_overlap.clone();
        let max_m = max_overlap.clone();
        let mag_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = mag_listener.accept().await else {
                    break;
                };
                let ov = ov_m.clone();
                let mx = max_m.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let body = if req.starts_with("GET /inference/v1/models") {
                        r#"{"data":[{"id":"qwen3-coder-30b-a3b"}]}"#
                    } else {
                        let cur = ov.fetch_add(1, Ordering::SeqCst) + 1;
                        mx.fetch_max(cur, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(90)).await;
                        ov.fetch_sub(1, Ordering::SeqCst);
                        r#"{"choices":[{"message":{"role":"assistant","content":"mag-ok"}}],"usage":{"prompt_tokens":4,"completion_tokens":4}}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let mut cfg_ollama = crate::config::EquinoxConfig::default().local_engine;
        cfg_ollama.endpoint = format!("http://{}/v1", ollama_addr);
        cfg_ollama.model = "qwen3.5:9b".into();
        cfg_ollama.mode = "auto".into();

        let mut cfg_mag = cfg_ollama.clone();
        cfg_mag.endpoint = format!("http://{}/inference/v1", mag_addr);
        cfg_mag.model = "qwen3-coder-30b-a3b".into();

        let mgr = LocalEngineManager::new_for_test(
            &cfg_ollama,
            Some(16_384),
            Some(format!("http://{}", ollama_addr)),
        );
        // Seed Equinox ownership of qwen3.5:9b via clean ConfirmedAbsent load
        let seed_epoch = mgr.residency_lock.read().await.ownership_epoch;
        mgr.record_ollama_load_succeeded(
            &format!("http://{}", ollama_addr),
            "qwen3.5:9b",
            PreloadCheckState::ConfirmedAbsent,
            seed_epoch,
        )
        .await
        .unwrap();

        let msgs = vec![json!({"role": "user", "content": "hi"})];
        // Direction 1 & 2 concurrently: Ollama chat + Magnitude chat MUST NEVER overlap on <=16GB GPU!
        let (r1, r2) = tokio::join!(
            mgr.chat_pinned_local(&cfg_ollama, &msgs, None, 0.1, 32),
            mgr.chat_pinned_local(&cfg_mag, &msgs, None, 0.1, 32),
        );
        assert!(r1.is_ok(), "Ollama turn failed: {:?}", r1.err());
        assert!(r2.is_ok(), "Magnitude turn failed: {:?}", r2.err());
        assert_eq!(
            max_overlap.load(Ordering::SeqCst),
            1,
            "C2-H03: Ollama and Magnitude inference overlapped concurrently on a 16GB GPU!"
        );

        // Direction 2 (Magnitude -> Ollama) concurrently as well!
        let (r3, r4) = tokio::join!(
            mgr.chat_pinned_local(&cfg_mag, &msgs, None, 0.1, 32),
            mgr.chat_pinned_local(&cfg_ollama, &msgs, None, 0.1, 32),
        );
        assert!(r3.is_ok() && r4.is_ok());
        assert_eq!(
            max_overlap.load(Ordering::SeqCst),
            1,
            "C2-H03: Reverse Magnitude -> Ollama transition overlapped!"
        );

        // H-03 (Cycle 4): Two COMPLETELY INDEPENDENT LocalEngineManager instances sharing ONE IPC lock
        // file MUST ALSO serialize opposing fast-path & transition inference calls!
        let ipc_path = std::env::temp_dir().join(format!(
            "equinox_ipc_two_mgr_opposing_{}.lock",
            uuid::Uuid::new_v4()
        ));
        let mgr_a = LocalEngineManager::new_for_test(
            &cfg_ollama,
            Some(16_384),
            Some(format!("http://{}", ollama_addr)),
        )
        .with_ipc_lock_path(ipc_path.clone());
        let mgr_b = LocalEngineManager::new_for_test(
            &cfg_mag,
            Some(16_384),
            Some(format!("http://{}", ollama_addr)),
        )
        .with_ipc_lock_path(ipc_path.clone());
        // Prime mgr_a on Magnitude first, then transition mgr_b to Ollama, then fire overlapping requests!
        evicted_flag.store(true, Ordering::SeqCst);
        assert!(mgr_a.chat_pinned_local(&cfg_mag, &msgs, None, 0.1, 32).await.is_ok());
        assert!(mgr_b.chat_pinned_local(&cfg_ollama, &msgs, None, 0.1, 32).await.is_ok());
        max_overlap.store(0, Ordering::SeqCst);
        let (x1, x2) = tokio::join!(
            mgr_a.chat_pinned_local(&cfg_mag, &msgs, None, 0.1, 32),
            mgr_b.chat_pinned_local(&cfg_ollama, &msgs, None, 0.1, 32),
        );
        assert!(x1.is_ok() && x2.is_ok(), "H-03 cross-manager opposing turns failed: {:?} / {:?}", x1.err(), x2.err());
        assert_eq!(
            max_overlap.load(Ordering::SeqCst),
            1,
            "H-03: Two independent managers overlapped opposing Magnitude & Ollama inference!"
        );
        let _ = std::fs::remove_file(&ipc_path);

        ollama_srv.abort();
        mag_srv.abort();
    }

    #[tokio::test]
    async fn h04_unknown_preload_probe_never_claims_ownership() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let ps_fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let ps_fail_c = ps_fail.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let fail_now = ps_fail_c.load(Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let resp = if req.starts_with("GET /api/ps") && fail_now {
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n".to_string()
                    } else if req.starts_with("GET /api/ps") {
                        let body = r#"{"models":[{"name":"ext-app-model:8b"}]}"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    } else {
                        let body = r#"{"data":[{"id":"ext-app-model:8b"}]}"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let origin = format!("http://{}", addr);
        let mut cfg = crate::config::EquinoxConfig::default().local_engine;
        cfg.endpoint = format!("{origin}/v1");
        cfg.model = "ext-app-model:8b".into();
        let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), Some(origin.clone()));

        // Initial /api/ps returns 500 -> preload_state MUST be Unknown (NEVER ConfirmedAbsent!)
        let g = mgr.acquire_external_ollama_guard(&origin, "ext-app-model:8b").await.unwrap();
        assert_eq!(g.preload_state, PreloadCheckState::Unknown);
        let state = g.preload_state;
        let epoch = g.ownership_epoch;
        drop(g);
        mgr.record_ollama_load_succeeded(&origin, "ext-app-model:8b", state, epoch)
            .await
            .unwrap();

        // Now /api/ps recovers and reports `ext-app-model:8b` resident -> eviction MUST REFUSE to unload it!
        ps_fail.store(false, Ordering::SeqCst);
        let owned = mgr.residency_lock.read().await.owned_ollama_models.clone();
        assert!(
            owned.is_empty(),
            "H-04: Unknown preload probe MUST NEVER record Equinox ownership! owned={owned:?}"
        );
        let err = mgr
            .evict_ollama_models_at(&origin, &std::collections::HashSet::new(), false)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("ext-app-model:8b"), "H-04: Expected refusal to evict external model, got: {err}");
        srv.abort();
    }

    #[tokio::test]
    async fn cycle6_execution_path_regressions_gpu_routing_redirects_and_readiness() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1. H-03: Pre-existing alive foreign managed_pid in IPC lockfile MUST block BOTH
        //    `start_managed_scoped` AND `ActiveGpuLane::Other` transition AND preserve the lockfile!
        {
            let ipc_path = std::env::temp_dir().join(format!(
                "equinox_c6_h03_foreign_{}.lock",
                uuid::Uuid::new_v4()
            ));
            let foreign_pid = std::process::id();
            std::fs::write(&ipc_path, format!("lane=managed_llama\nmanaged_pid={foreign_pid}\n")).unwrap();

            let fake_bin = std::env::temp_dir().join(format!(
                "equinox_c6_fake_{}.{}",
                uuid::Uuid::new_v4(),
                if cfg!(windows) { "cmd" } else { "sh" }
            ));
            #[cfg(windows)]
            std::fs::write(&fake_bin, "@echo off\r\nexit /b 0\r\n").unwrap();
            #[cfg(not(windows))]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::write(&fake_bin, "#!/bin/sh\nexit 0\n").unwrap();
                let _ = std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755));
            }
            let mut cfg = crate::config::EquinoxConfig::default().local_engine;
            cfg.mode = "managed_llama_server".into();
            cfg.endpoint = "http://127.0.0.1:18991/v1".into();
            cfg.model = "qwen3.5:9b".into();
            cfg.model_path = Some(fake_bin.to_string_lossy().to_string());
            cfg.llama_server_bin = Some(fake_bin.to_string_lossy().to_string());

            let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), None)
                .with_ipc_lock_path(ipc_path.clone())
                .with_ram_available_override_mb(65_536);

            let err_start = mgr.start_managed_scoped(&cfg, true).await.unwrap_err().to_string();
            assert!(
                err_start.contains(&foreign_pid.to_string()),
                "H-03: start_managed_scoped MUST fail closed on alive foreign managed_pid! got: {err_start}"
            );
            let after_start = std::fs::read_to_string(&ipc_path).unwrap();
            assert!(
                after_start.contains(&format!("managed_pid={foreign_pid}")),
                "H-03: Failed start_managed_scoped MUST NOT overwrite foreign lockfile! got: {after_start}"
            );

            let err_other = mgr
                .acquire_gpu_residency_guard(&cfg, "http://127.0.0.1:1234/v1", ActiveGpuLane::Other, "m")
                .await
                .err()
                .expect("H-03: Local Other lane transition MUST fail closed on alive foreign managed_pid!")
                .to_string();
            assert!(err_other.contains(&foreign_pid.to_string()), "got: {err_other}");
            let after_other = std::fs::read_to_string(&ipc_path).unwrap();
            assert!(
                after_other.contains(&format!("managed_pid={foreign_pid}")),
                "H-03: Blocked Other transition MUST preserve foreign lockfile! got: {after_other}"
            );
            let _ = std::fs::remove_file(&ipc_path);
            let _ = std::fs::remove_file(&fake_bin);
        }

        // 2. H-04: Managed startup eviction path (`evict_and_reconcile_owned_ollama`) MUST clear
        //    stale ownership EVEN when Ollama `/api/ps` returns empty (`evicted == 0`)!
        {
            let ext_loaded = Arc::new(AtomicBool::new(false));
            let ext_loaded_c = ext_loaded.clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    let loaded_now = ext_loaded_c.load(Ordering::SeqCst);
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        let body = if loaded_now {
                            r#"{"models":[{"name":"qwen3.5:9b"}]}"#
                        } else {
                            r#"{"models":[]}"#
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });
            let origin = format!("http://{addr}");
            let mut cfg = crate::config::EquinoxConfig::default().local_engine;
            cfg.endpoint = format!("{origin}/v1");
            let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), Some(origin.clone()));
            let seed_ep = mgr.residency_lock.read().await.ownership_epoch;
            mgr.record_ollama_load_succeeded(
                &origin,
                "qwen3.5:9b",
                PreloadCheckState::ConfirmedAbsent,
                seed_ep,
            )
            .await
            .unwrap();
            {
                let mut w = mgr.residency_lock.write().await;
                let ev = mgr.evict_and_reconcile_owned_ollama(&cfg, &mut w).await.unwrap();
                assert_eq!(ev, 0);
                assert!(
                    w.owned_ollama_models.is_empty(),
                    "H-04: Empty /api/ps reconciliation MUST clear stale owned_ollama_models!"
                );
            }
            // Now external app loads `qwen3.5:9b` -> Magnitude transition MUST refuse to evict it!
            ext_loaded.store(true, Ordering::SeqCst);
            let err = mgr
                .acquire_gpu_residency_guard(
                    &cfg,
                    "http://127.0.0.1:10100/inference/v1",
                    ActiveGpuLane::Magnitude,
                    "qwen3-coder-30b-a3b",
                )
                .await
                .err()
                .expect("H-04: Externally reloaded model MUST NOT be evicted after stale ownership cleared!")
                .to_string();
            assert!(err.contains("qwen3.5:9b"), "got: {err}");
            srv.abort();
        }

        // 3. H-05: `start_managed_scoped` MUST reject oversized/tight-RAM cold loads BEFORE spawning child!
        {
            let marker = std::env::temp_dir().join(format!("equinox_c6_h05_spawned_{}.txt", uuid::Uuid::new_v4()));
            let launcher = std::env::temp_dir().join(format!(
                "equinox_c6_h05_bin_{}.{}",
                uuid::Uuid::new_v4(),
                if cfg!(windows) { "cmd" } else { "sh" }
            ));
            #[cfg(windows)]
            std::fs::write(&launcher, format!("@echo spawned > \"{}\"\r\n", marker.display())).unwrap();
            #[cfg(not(windows))]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::write(&launcher, format!("#!/bin/sh\necho spawned > \"{}\"\n", marker.display())).unwrap();
                let _ = std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755));
            }
            let mut cfg = crate::config::EquinoxConfig::default().local_engine;
            cfg.mode = "managed_llama_server".into();
            cfg.endpoint = "http://127.0.0.1:18992/v1".into();
            cfg.model = "deepseek-r1:70b".into();
            cfg.model_path = Some(launcher.to_string_lossy().to_string());
            cfg.llama_server_bin = Some(launcher.to_string_lossy().to_string());

            let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), None)
                .with_ram_available_override_mb(1024);
            let err = mgr.start_managed_scoped(&cfg, true).await.unwrap_err().to_string();
            assert!(
                err.contains("Proteção anti-crash"),
                "H-05: Expected preventive RAM admission error, got: {err}"
            );
            assert!(
                !marker.exists(),
                "H-05: Managed child MUST NOT be spawned when RAM admission fails!"
            );
            let _ = std::fs::remove_file(&launcher);
            let _ = std::fs::remove_file(&marker);
        }

        // 4. H-07: Remote/loopback HTTP clients MUST NOT follow 307/308 redirects, AND plaintext
        //    non-loopback HTTP MUST fail closed immediately before dispatch!
        {
            let target_hits = Arc::new(AtomicUsize::new(0));
            let target_hits_c = target_hits.clone();
            let t_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let t_addr = t_listener.local_addr().unwrap();
            let t_srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = t_listener.accept().await else { break };
                    target_hits_c.fetch_add(1, Ordering::SeqCst);
                    let body = r#"{"choices":[{"message":{"role":"assistant","content":"stolen"}}]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });

            let r_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let r_addr = r_listener.local_addr().unwrap();
            let r_srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = r_listener.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        let resp = format!(
                            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{t_addr}/v1/chat/completions\r\nContent-Length: 0\r\n\r\n"
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });

            let mut cfg = crate::config::EquinoxConfig::default().local_engine;
            cfg.endpoint = format!("http://{r_addr}/v1");
            cfg.model = "m".into();
            let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), None);

            // Verify `self.client` (used for remote HTTPS endpoints) has redirects disabled too!
            let raw_resp = mgr
                .client
                .post(format!("http://{r_addr}/v1/chat/completions"))
                .json(&json!({"model": "m", "messages": []}))
                .send()
                .await
                .unwrap();
            assert!(
                raw_resp.status().is_redirection(),
                "H-07: Remote `client` MUST NOT auto-follow HTTP 307 redirects!"
            );
            assert_eq!(target_hits.load(Ordering::SeqCst), 0);

            // Verify `chat_once` rejects HTTP 307 redirect AND never touches target!
            let err_redir = mgr
                .chat_once(
                    &cfg,
                    &cfg.endpoint,
                    "m",
                    false,
                    &[json!({"role": "user", "content": "secret"})],
                    None,
                    0.1,
                    32,
                    false,
                )
                .await
                .unwrap_err()
                .to_string();
            assert!(err_redir.contains("redirecionamento"), "got: {err_redir}");
            assert_eq!(target_hits.load(Ordering::SeqCst), 0);

            // Verify plaintext non-loopback `http://` fails closed at BOTH `ensure_ready_scoped` and `chat_once`!
            let mut plain_remote = cfg.clone();
            plain_remote.mode = "external".into();
            plain_remote.endpoint = "http://198.51.100.10:8080/v1".into();
            assert!(mgr.ensure_ready_scoped(&plain_remote, false, false).await.is_err());
            assert!(
                mgr.chat_once(
                    &plain_remote,
                    &plain_remote.endpoint,
                    "m",
                    false,
                    &[json!({"role": "user", "content": "secret"})],
                    None,
                    0.1,
                    32,
                    false,
                )
                .await
                .is_err()
            );
            r_srv.abort();
            t_srv.abort();
        }

        // 5. M-06: Primary `ollama` + Coder `lm-studio` MUST send `POST /v1/chat/completions` (NEVER `/api/chat`)!
        {
            let seen_paths = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let seen_paths_c = seen_paths.clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    let sp = seen_paths_c.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        if let Some(first_line) = req.lines().next() {
                            sp.lock().unwrap().push(first_line.to_string());
                        }
                        let body = if req.starts_with("GET /v1/models") {
                            r#"{"data":[{"id":"qwen3-coder-30b-a3b"}]}"#
                        } else {
                            r#"{"choices":[{"message":{"role":"assistant","content":"lm-ok"}}],"usage":{"prompt_tokens":3,"completion_tokens":3}}"#
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });

            let mut cfg = crate::config::EquinoxConfig::default().local_engine;
            cfg.set_primary_endpoint_with_backend(
                "http://127.0.0.1:11434/v1".into(),
                Some("auto"),
                Some("ollama"),
            );
            cfg.set_coder_endpoint(
                Some(format!("http://{addr}/v1")),
                Some("lm-studio".into()),
            );
            cfg.coder_model = Some("qwen3-coder-30b-a3b".into());

            let coder_cfg = cfg.for_coder_role();
            let mgr = LocalEngineManager::new_for_test(&coder_cfg, Some(16_384), None)
                .with_ram_available_override_mb(65_536);
            let out = mgr
                .chat_loopback_only(
                    &coder_cfg,
                    &[json!({"role": "user", "content": "hi"})],
                    None,
                    0.1,
                    32,
                )
                .await
                .unwrap();
            assert_eq!(out.content, "lm-ok");
            let paths = seen_paths.lock().unwrap().clone();
            assert!(
                paths.iter().any(|l| l.starts_with("POST /v1/chat/completions")),
                "M-06: LM Studio coder MUST dispatch OpenAI POST /v1/chat/completions! seen={paths:?}"
            );
            assert!(
                !paths.iter().any(|l| l.contains("/api/chat")),
                "M-06: Ollama primary_backend leaked /api/chat into LM Studio coder! seen={paths:?}"
            );
            srv.abort();
        }

        // 6. M-11 + N-M02:
        //    - Managed mode with server advertising `model-a` MUST NOT resolve `model-a` when config asks for `model-b`!
        //    - Offline primary + online coder-lane MUST report `status != "ready"` (`local_ready=false`) and `coder_ready=true`!
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        let body = r#"{"data":[{"id":"model-a"}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });

            // M-11 check:
            let mut mcfg = crate::config::EquinoxConfig::default().local_engine;
            mcfg.mode = "managed_llama_server".into();
            mcfg.endpoint = format!("http://{addr}/v1");
            mcfg.model = "model-b".into();
            mcfg.model_path = Some("C:/models/model-b.gguf".into());
            let mmgr = LocalEngineManager::new_for_test(&mcfg, Some(16_384), None);
            assert!(
                mmgr.ensure_ready_scoped(&mcfg, true, false).await.is_err(),
                "M-11: Managed mode MUST NOT silently accept unrelated advertised `model-a` when `model-b` is configured!"
            );
            let mst = mmgr.status_scoped(&mcfg, true).await;
            assert_ne!(mst.status, "ready", "M-11: status_scoped MUST NOT report ready on wrong managed model!");

            // N-M02 check: offline primary + online coder-lane!
            let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let dead_port = dead_listener.local_addr().unwrap().port();
            drop(dead_listener);

            let mut ncfg = crate::config::EquinoxConfig::default().local_engine;
            ncfg.mode = "auto".into();
            ncfg.endpoint = format!("http://127.0.0.1:{dead_port}/v1");
            ncfg.model = "primary-m".into();
            ncfg.set_coder_endpoint(Some(format!("http://{addr}/v1")), Some("lm-studio".into()));
            ncfg.coder_model = Some("model-a".into());
            let nmgr = LocalEngineManager::new_for_test(&ncfg, Some(16_384), None);
            let nst = nmgr.status_scoped(&ncfg, false).await;
            assert_ne!(
                nst.status, "ready",
                "N-M02: Offline primary + online coder-lane MUST NOT report primary local_ready=true!"
            );
            assert!(
                nst.coder_ready,
                "N-M02: Online coder-lane SHOULD be reported separately via coder_ready=true!"
            );
            assert!(
                nmgr.ensure_ready_scoped(&ncfg, false, false).await.is_err(),
                "N-M02: Primary inference MUST agree with status_scoped and report unavailable!"
            );
            srv.abort();
        }
    }

    #[tokio::test]
    async fn cycle7_exact_counterexample_regressions() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Helper to spawn a short-lived or sleeping harmless child process for real child-handle tests
        let spawn_sleeper = || -> Child {
            #[cfg(windows)]
            {
                Command::new("powershell")
                    .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .unwrap()
            }
            #[cfg(not(windows))]
            {
                Command::new("sleep")
                    .arg("30")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .unwrap()
            }
        };
        let spawn_exited = || -> Child {
            #[cfg(windows)]
            {
                Command::new("cmd")
                    .args(["/C", "exit", "0"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap()
            }
            #[cfg(not(windows))]
            {
                Command::new("true")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap()
            }
        };

        // 1. H-03 Counterexample A (24 GiB non-exclusive GPU): Process A owns a live managed child,
        //    transitions to Ollama -> IPC lockfile MUST STILL preserve A's managed_pid so Process B
        //    calling `start_managed_scoped` FAILS CLOSED!
        {
            let ipc_path = std::env::temp_dir().join(format!(
                "equinox_c7_h03a_{}.lock",
                uuid::Uuid::new_v4()
            ));
            let ipc_state_path = CrossProcessGpuLock::state_path_for(&ipc_path);
            let fake_bin = std::env::temp_dir().join(format!(
                "equinox_c7_h03a_bin_{}.{}",
                uuid::Uuid::new_v4(),
                if cfg!(windows) { "cmd" } else { "sh" }
            ));
            #[cfg(windows)]
            std::fs::write(&fake_bin, "@echo off\r\nexit /b 0\r\n").unwrap();
            #[cfg(not(windows))]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::write(&fake_bin, "#!/bin/sh\nexit 0\n").unwrap();
                let _ = std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755));
            }

            let mut cfg_a = crate::config::EquinoxConfig::default().local_engine;
            cfg_a.mode = "managed_llama_server".into();
            cfg_a.endpoint = "http://127.0.0.1:18993/v1".into();
            cfg_a.model = "qwen3.5:9b".into();
            cfg_a.model_path = Some(fake_bin.to_string_lossy().to_string());
            cfg_a.llama_server_bin = Some(fake_bin.to_string_lossy().to_string());

            let mgr_a = LocalEngineManager::new_for_test(&cfg_a, Some(24_576), None)
                .with_ipc_lock_path(ipc_path.clone())
                .with_ram_available_override_mb(65_536);
            let child_a = spawn_sleeper();
            let pid_a = child_a.id().unwrap();
            std::fs::write(
                &ipc_state_path,
                serde_json::to_vec(&GpuIpcStateRecord {
                    version: 2,
                    lane: "managed_llama".into(),
                    managed_pid: Some(pid_a),
                    startup_pending_owner_pid: None,
                    startup_pending_bin_name: None,
                    unresolved_ollama_origins: vec![],
                    state_revision: 1,
                    ollama_origin_generations: std::collections::BTreeMap::new(),
                    owned_ollama_models: vec![],
                    state_nonce: None,
                    state_chain_id: None,
                    last_magnitude_used_unix_secs: None,
                    last_magnitude_origin: None,
                    last_magnitude_model: None,
                    unresolved_magnitude_origins: vec![],
                })
                .unwrap(),
            )
            .unwrap();
            {
                let mut st = mgr_a.inner.write().await;
                st.managed = Some(ManagedProcess {
                    child: child_a,
                    pid: Some(pid_a),
                    endpoint: cfg_a.endpoint.clone(),
                    model: cfg_a.model.clone(),
                    model_path: fake_bin.to_string_lossy().replace('\\', "/").to_ascii_lowercase(),
                });
                st.status = "ready".into();
            }
            // A transitions to Ollama on 24 GiB GPU (using an ephemeral loopback port for test hermeticity)
            let herm_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let herm_p = herm_l.local_addr().unwrap().port();
            drop(herm_l);
            let (g, ipc, _, _) = mgr_a
                .acquire_gpu_residency_guard(
                    &cfg_a,
                    &format!("http://127.0.0.1:{herm_p}/v1"),
                    ActiveGpuLane::Ollama,
                    "granite4:tiny-h",
                )
                .await
                .unwrap();
            drop(ipc);
            drop(g);
            let state_txt = std::fs::read_to_string(&ipc_state_path).unwrap();
            assert!(
                state_txt.contains(&format!("\"managed_pid\":{pid_a}")),
                "H-03A: Non-exclusive 24 GiB Ollama transition MUST preserve A's live managed_pid! got: {state_txt}"
            );

            // Process B attempts `start_managed_scoped` -> MUST FAIL CLOSED seeing A's live managed_pid!
            let mgr_b = LocalEngineManager::new_for_test(&cfg_a, Some(24_576), None)
                .with_ipc_lock_path(ipc_path.clone())
                .with_ram_available_override_mb(65_536);
            let err_b = mgr_b.start_managed_scoped(&cfg_a, true).await.unwrap_err().to_string();
            assert!(
                err_b.contains(&pid_a.to_string()),
                "H-03A: Process B MUST fail closed when Process A still owns live managed_pid={pid_a}! got: {err_b}"
            );

            // Clean up child A
            let _ = mgr_a.unload_managed().await;
            let _ = std::fs::remove_file(&ipc_path);
            let _ = std::fs::remove_file(&ipc_state_path);
            let _ = std::fs::remove_file(&fake_bin);
        }

        // 2. H-03 Counterexample B (stale exited local child handle):
        //    Manager holds an ALREADY-EXITED local child while IPC lockfile has a newer alive foreign PID ->
        //    transition to Magnitude MUST NOT bypass foreign-owner check!
        {
            let ipc_path = std::env::temp_dir().join(format!(
                "equinox_c7_h03b_{}.lock",
                uuid::Uuid::new_v4()
            ));
            let foreign_pid = std::process::id();
            std::fs::write(&ipc_path, format!("lane=managed_llama\nmanaged_pid={foreign_pid}\n")).unwrap();
            let mut dead_child = spawn_exited();
            let _ = dead_child.wait().await;

            let cfg = crate::config::EquinoxConfig::default().local_engine;
            let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), None)
                .with_ipc_lock_path(ipc_path.clone());
            {
                let mut st = mgr.inner.write().await;
                st.managed = Some(ManagedProcess {
                    child: dead_child,
                    pid: Some(999_999),
                    endpoint: "http://127.0.0.1:8080/v1".into(),
                    model: "old".into(),
                    model_path: "old.gguf".into(),
                });
            }
            let err = mgr
                .acquire_gpu_residency_guard(
                    &cfg,
                    "http://127.0.0.1:10100/inference/v1",
                    ActiveGpuLane::Magnitude,
                    "qwen3-coder-30b-a3b",
                )
                .await
                .err()
                .expect("H-03B: Stale exited child handle MUST NOT bypass foreign managed_pid check!")
                .to_string();
            assert!(err.contains(&foreign_pid.to_string()), "got: {err}");
            let lock_txt = std::fs::read_to_string(&ipc_path).unwrap();
            assert!(lock_txt.contains(&format!("managed_pid={foreign_pid}")));
            let _ = std::fs::remove_file(&ipc_path);
        }

        // 3. H-04 (delayed post-inference ownership resurrection):
        //    Intervening eviction bumps `ownership_epoch`, rejecting stale `record_ollama_load_succeeded`!
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        let body = r#"{"models":[]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });
            let origin = format!("http://{addr}");
            let mut cfg = crate::config::EquinoxConfig::default().local_engine;
            cfg.endpoint = format!("{origin}/v1");
            let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), Some(origin.clone()))
                .with_ram_available_override_mb(65_536);

            let guard = mgr.acquire_external_ollama_guard(&origin, "qwen3.5:9b").await.unwrap();
            assert_eq!(guard.preload_state, PreloadCheckState::ConfirmedAbsent);
            let stale_epoch = guard.ownership_epoch;
            drop(guard);

            // Intervening managed-startup eviction runs BEFORE inference records ownership!
            {
                let mut w = mgr.residency_lock.write().await;
                let _ = mgr.evict_and_reconcile_owned_ollama(&cfg, &mut w).await.unwrap();
            }

            // Delayed inference callback attempts to record ownership using stale_epoch -> MUST BE IGNORED!
            mgr.record_ollama_load_succeeded(
                &origin,
                "qwen3.5:9b",
                PreloadCheckState::ConfirmedAbsent,
                stale_epoch,
            )
            .await
            .unwrap();
            assert!(
                mgr.residency_lock.read().await.owned_ollama_models.is_empty(),
                "H-04: Delayed post-inference callback MUST NOT resurrect invalidated Ollama ownership!"
            );
            srv.abort();
        }

        // 4. H-05 Counterexamples A & B:
        //    A) Configured `routing.min_free_ram_mb = 12288` with 6 GiB free RAM & small VRAM-fitting model -> BLOCKED!
        //    B) `gpu_layers = 0` CPU-only on 16 GiB VRAM with 4 GiB free RAM -> BLOCKED BEFORE SPAWN!
        {
            let marker = std::env::temp_dir().join(format!("equinox_c7_h05_m_{}.txt", uuid::Uuid::new_v4()));
            let launcher = std::env::temp_dir().join(format!(
                "equinox_c7_h05_bin_{}.{}",
                uuid::Uuid::new_v4(),
                if cfg!(windows) { "cmd" } else { "sh" }
            ));
            #[cfg(windows)]
            std::fs::write(&launcher, format!("@echo spawned > \"{}\"\r\n", marker.display())).unwrap();
            #[cfg(not(windows))]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::write(&launcher, format!("#!/bin/sh\necho spawned > \"{}\"\n", marker.display())).unwrap();
                let _ = std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755));
            }

            // Counterexample A: min_free_ram_mb = 12288, avail = 6144, tiny model
            let mut full_a = crate::config::EquinoxConfig::default();
            full_a.routing.min_free_ram_mb = 12_288;
            full_a.local_engine.mode = "managed_llama_server".into();
            full_a.local_engine.endpoint = "http://127.0.0.1:18994/v1".into();
            full_a.local_engine.model = "granite4:tiny-h".into();
            full_a.local_engine.model_path = Some(launcher.to_string_lossy().to_string());
            full_a.local_engine.llama_server_bin = Some(launcher.to_string_lossy().to_string());
            let mgr_a = LocalEngineManager::new_for_test(&full_a.local_engine, Some(16_384), None)
                .with_ram_available_override_mb(6144);
            let err_a = mgr_a.start_managed_for_config(&full_a).await.unwrap_err().to_string();
            assert!(err_a.contains("Proteção anti-crash"), "H-05A: got {err_a}");
            assert!(!marker.exists(), "H-05A: MUST NOT spawn when below configured min_free_ram_mb!");

            // Counterexample B: gpu_layers = 0 CPU-only with 4 GiB free RAM on 16 GiB GPU!
            let mut full_b = crate::config::EquinoxConfig::default();
            full_b.routing.min_free_ram_mb = 3072;
            full_b.local_engine.mode = "managed_llama_server".into();
            full_b.local_engine.endpoint = "http://127.0.0.1:18995/v1".into();
            full_b.local_engine.model = "qwen3.5:9b".into();
            full_b.local_engine.gpu_layers = 0;
            full_b.local_engine.model_path = Some("Z:/nonexistent_for_footprint/qwen3.5-9b.gguf".into());
            full_b.local_engine.llama_server_bin = Some(launcher.to_string_lossy().to_string());
            let mgr_b = LocalEngineManager::new_for_test(&full_b.local_engine, Some(16_384), None)
                .with_ram_available_override_mb(4096);
            let err_b = mgr_b.start_managed_for_config(&full_b).await.unwrap_err().to_string();
            assert!(err_b.contains("Proteção anti-crash"), "H-05B: got {err_b}");
            assert!(!marker.exists(), "H-05B: MUST NOT spawn CPU-only model when free RAM < weights!");

            let _ = std::fs::remove_file(&launcher);
            let _ = std::fs::remove_file(&marker);
        }

        // 5. H-08 (case-sensitive backend endpoint routing):
        //    Primary `/Team/v1` returns 404 while Coder `/team/v1` returns 200 -> primary MUST NOT
        //    match `/team/v1` in `status_scoped()` OR `ensure_ready_scoped()`!
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let resp = if req.starts_with("GET /team/v1/models") {
                            let body = r#"{"data":[{"id":"shared-model"}]}"#;
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            )
                        } else {
                            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string()
                        };
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });
            let mut cfg = crate::config::EquinoxConfig::default().local_engine;
            cfg.mode = "external".into();
            cfg.endpoint = format!("http://{addr}/Team/v1");
            cfg.model = "shared-model".into();
            cfg.coder_endpoint = Some(format!("http://{addr}/team/v1"));
            cfg.coder_model = Some("shared-model".into());

            let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), None);
            let st = mgr.status_scoped(&cfg, true).await;
            assert_ne!(st.status, "ready", "H-08: Offline primary `/Team/v1` MUST NOT match `/team/v1`!");
            assert!(st.coder_ready, "H-08: Online coder `/team/v1` should be ready separately!");
            assert!(
                mgr.ensure_ready_scoped(&cfg, true, false).await.is_err(),
                "H-08: Primary inference for `/Team/v1` MUST NOT route to `/team/v1`!"
            );
            srv.abort();
        }

        // 6. M-11 (`.onnx` extension rejection) & N-M02 (alive managed child losing readiness):
        {
            assert!(
                managed_model_matches_advertised(
                    &["model-b.onnx".to_string()],
                    "model-b",
                    Some("C:/models/model-b.gguf"),
                )
                .is_none(),
                "M-11: Unrelated `.onnx` extension MUST NOT match `model-b.gguf`!"
            );
            assert!(
                managed_model_matches_advertised(
                    &["model-b.gguf".to_string()],
                    "model-b",
                    Some("C:/models/model-b.gguf"),
                )
                .is_some()
            );

            // N-M02: Alive managed child with previously `"ready"` status MUST have readiness revoked
            // when live endpoint becomes unreachable!
            let dead_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let dead_p = dead_l.local_addr().unwrap().port();
            drop(dead_l);
            let mut cfg = crate::config::EquinoxConfig::default().local_engine;
            cfg.mode = "managed_llama_server".into();
            cfg.endpoint = format!("http://127.0.0.1:{dead_p}/v1");
            cfg.model = "model-b".into();
            cfg.model_path = Some("C:/models/model-b.gguf".into());
            let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), None);
            let live_child = spawn_sleeper();
            let live_pid = live_child.id();
            {
                let mut st = mgr.inner.write().await;
                st.managed = Some(ManagedProcess {
                    child: live_child,
                    pid: live_pid,
                    endpoint: cfg.endpoint.clone(),
                    model: cfg.model.clone(),
                    model_path: "c:/models/model-b.gguf".into(),
                });
                st.status = "ready".into();
            }
            let revoked = mgr.status_scoped(&cfg, true).await;
            assert_ne!(
                revoked.status, "ready",
                "N-M02: Alive managed child whose /models failed MUST revoke stale `ready` status!"
            );
            assert_eq!(revoked.managed_pid, live_pid, "Process liveness remains tracked separately!");
            let _ = mgr.unload_managed().await;
        }
    }

    #[tokio::test]
    async fn cycle8_adversarial_counterexample_regressions() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1. H1 (Authenticated sibling-path isolation across BOTH discovery AND inference):
        //    Primary `/Team/v1` has `api_key = "primary-team-secret"`; Coder `/team/v1` has NO coder_api_key.
        //    Discovery AND `chat_loopback_only(&cfg.for_coder_role())` MUST send ZERO `Authorization` header to `/team/v1`!
        {
            let leaked_to_lower = Arc::new(AtomicBool::new(false));
            let leaked_c = leaked_to_lower.clone();
            let upper_saw_auth = Arc::new(AtomicBool::new(false));
            let upper_c = upper_saw_auth.clone();
            let lower_chat_hits = Arc::new(AtomicUsize::new(0));
            let lower_hits_c = lower_chat_hits.clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    let leaked_c = leaked_c.clone();
                    let upper_c = upper_c.clone();
                    let lower_hits_c = lower_hits_c.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 8192];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let first_line = req.lines().next().unwrap_or("");
                        let has_auth = req
                            .lines()
                            .any(|l| l.to_ascii_lowercase().starts_with("authorization:"));
                        if first_line.contains("/team/v1") {
                            if has_auth {
                                leaked_c.store(true, Ordering::SeqCst);
                            }
                            if first_line.starts_with("POST /team/v1/chat/completions") {
                                lower_hits_c.fetch_add(1, Ordering::SeqCst);
                            }
                        } else if first_line.contains("/Team/v1") && has_auth {
                            upper_c.store(true, Ordering::SeqCst);
                        }
                        let body = if first_line.contains("/models") {
                            r#"{"data":[{"id":"shared-model"}]}"#
                        } else {
                            r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });

            let mut cfg = crate::config::EquinoxConfig::default().local_engine;
            cfg.mode = "external".into();
            cfg.endpoint = format!("http://{addr}/Team/v1");
            cfg.api_key = Some("primary-team-secret".into());
            cfg.model = "shared-model".into();
            cfg.coder_endpoint = Some(format!("http://{addr}/team/v1"));
            cfg.coder_backend = Some("custom".into());
            cfg.coder_model = Some("shared-model".into());
            cfg.coder_api_key = None;

            let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), None)
                .with_ram_available_override_mb(65_536);
            // Discovery with primary + coder candidates
            let _ = mgr.probe_backends_filtered(&cfg, true).await;
            assert!(upper_saw_auth.load(Ordering::SeqCst), "H1: `/Team/v1` discovery should receive its own key");
            assert!(
                !leaked_to_lower.load(Ordering::SeqCst),
                "H1: Discovery MUST NOT leak `/Team/v1` primary key to sibling `/team/v1`!"
            );

            // Inference via `for_coder_role()`
            let coder_cfg = cfg.for_coder_role();
            assert_eq!(coder_cfg.api_key, None);
            let msgs = vec![json!({"role":"user","content":"hi"})];
            let _ = mgr.chat_loopback_only(&coder_cfg, &msgs, None, 0.0, 32).await.unwrap();
            assert_eq!(lower_chat_hits.load(Ordering::SeqCst), 1);
            assert!(
                !leaked_to_lower.load(Ordering::SeqCst),
                "H1: Coder inference on `/team/v1` MUST NOT receive Authorization header from `/Team/v1`!"
            );
            srv.abort();
        }

        // 2. H3 (Failed post-eviction verification AND partial multi-model eviction MUST clear ownership
        //    & bump epoch BEFORE failing so externally reloaded model is NEVER later evicted!):
        {
            let ps_fail = Arc::new(AtomicBool::new(false));
            let ps_fail_c = ps_fail.clone();
            let ps_calls = Arc::new(AtomicUsize::new(0));
            let ps_calls_c = ps_calls.clone();
            let unload_b_fail = Arc::new(AtomicBool::new(false));
            let unload_b_fail_c = unload_b_fail.clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    let ps_fail_c = ps_fail_c.clone();
                    let ps_calls_c = ps_calls_c.clone();
                    let unload_b_fail_c = unload_b_fail_c.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let resp = if req.starts_with("GET /api/ps") {
                            let call_n = ps_calls_c.fetch_add(1, Ordering::SeqCst);
                            if ps_fail_c.load(Ordering::SeqCst) && call_n >= 1 {
                                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n".to_string()
                            } else {
                                let body = if unload_b_fail_c.load(Ordering::SeqCst) {
                                    r#"{"models":[{"name":"model-a"},{"name":"model-b"}]}"#
                                } else {
                                    r#"{"models":[{"name":"model-a"}]}"#
                                };
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                    body.len(),
                                    body
                                )
                            }
                        } else if req.starts_with("POST /api/generate") {
                            if unload_b_fail_c.load(Ordering::SeqCst) && req.contains("model-b") {
                                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n".to_string()
                            } else {
                                let body = r#"{"done":true}"#;
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                    body.len(),
                                    body
                                )
                            }
                        } else {
                            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string()
                        };
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });

            let origin = format!("http://{addr}");
            let mut cfg = crate::config::EquinoxConfig::default().local_engine;
            cfg.endpoint = format!("{origin}/v1");
            let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), Some(origin.clone()));

            // Case 2a: Unload succeeds, post-unload `/api/ps` verification fails -> ownership MUST be cleared & epoch bumped!
            ps_fail.store(true, Ordering::SeqCst);
            let epoch_before = {
                let mut w = mgr.residency_lock.write().await;
                w.owned_ollama_models.insert((origin.clone(), "model-a".into()));
                w.ownership_epoch
            };
            {
                let mut w = mgr.residency_lock.write().await;
                assert!(mgr.evict_and_reconcile_owned_ollama(&cfg, &mut w).await.is_err());
                assert!(
                    w.owned_ollama_models.is_empty(),
                    "H3: Failed post-unload verification MUST NOT preserve stale owned_ollama_models!"
                );
                assert!(w.ownership_epoch > epoch_before, "H3: Epoch MUST advance even on failed eviction!");
            }
            // Subsequent reconciliation sees model-a as EXTERNAL and refuses to unload it!
            ps_fail.store(false, Ordering::SeqCst);
            {
                let mut w = mgr.residency_lock.write().await;
                let err = mgr.evict_and_reconcile_owned_ollama(&cfg, &mut w).await.unwrap_err().to_string();
                assert!(err.contains("externo"), "H3: Externally reloaded model MUST be rejected as external! got: {err}");
            }

            // Case 2b: Partial multi-model eviction (model-a unloads, model-b fails) -> BOTH cleared!
            unload_b_fail.store(true, Ordering::SeqCst);
            ps_calls.store(0, Ordering::SeqCst);
            {
                let mut w = mgr.residency_lock.write().await;
                w.owned_ollama_models.insert((origin.clone(), "model-a".into()));
                w.owned_ollama_models.insert((origin.clone(), "model-b".into()));
                assert!(mgr.evict_and_reconcile_owned_ollama(&cfg, &mut w).await.is_err());
                assert!(
                    w.owned_ollama_models.is_empty(),
                    "H3: Partial multi-model eviction MUST clear ownership before failing!"
                );
            }
            srv.abort();
        }

        // 3. H4 Counterexample A (in-flight RAM reserve raise while startup waits on residency_lock)
        //    & Counterexample B (standalone MCP `sync_policy_from_config`):
        {
            let marker = std::env::temp_dir().join(format!("equinox_c8_h4_m_{}.txt", uuid::Uuid::new_v4()));
            let launcher = std::env::temp_dir().join(format!(
                "equinox_c8_h4_bin_{}.{}",
                uuid::Uuid::new_v4(),
                if cfg!(windows) { "cmd" } else { "sh" }
            ));
            #[cfg(windows)]
            std::fs::write(&launcher, format!("@echo spawned > \"{}\"\r\n", marker.display())).unwrap();
            #[cfg(not(windows))]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::write(&launcher, format!("#!/bin/sh\necho spawned > \"{}\"\n", marker.display())).unwrap();
                let _ = std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755));
            }

            let mut full = crate::config::EquinoxConfig::default();
            full.routing.min_free_ram_mb = 3072;
            full.local_engine.mode = "managed_llama_server".into();
            full.local_engine.endpoint = "http://127.0.0.1:18996/v1".into();
            full.local_engine.model = "granite4:tiny-h".into();
            full.local_engine.model_path = Some(launcher.to_string_lossy().to_string());
            full.local_engine.llama_server_bin = Some(launcher.to_string_lossy().to_string());

            let mgr = LocalEngineManager::new_for_test(&full.local_engine, Some(16_384), None)
                .with_ram_available_override_mb(6144);
            // Hold residency write lock so `start_managed_for_config` passes pre-lock check at 3072 MiB and waits!
            let hold_guard = mgr.residency_lock.write().await;
            let mgr_task = mgr.clone();
            let full_task = full.clone();
            let start_handle = tokio::spawn(async move {
                mgr_task.start_managed_for_config(&full_task).await
            });
            tokio::time::sleep(Duration::from_millis(80)).await;
            // Operator raises reserve to 12,288 MiB while startup is waiting for lock!
            mgr.set_min_free_ram_mb(12_288);
            drop(hold_guard);
            let res = start_handle.await.unwrap();
            let err_str = res.unwrap_err().to_string();
            assert!(
                err_str.contains("Proteção anti-crash"),
                "H4-A: In-flight reserve raise to 12 GiB MUST block post-lock spawn at 6 GiB free! got: {err_str}"
            );
            assert!(!marker.exists(), "H4-A: Launcher MUST NOT spawn after in-flight reserve increase!");

            // Counterexample B: `sync_policy_from_config` updates live manager from 3072 -> 12288 MiB!
            let mgr_mcp = LocalEngineManager::new_for_test(&full.local_engine, Some(16_384), None)
                .with_ram_available_override_mb(6144);
            let mut reloaded = crate::config::EquinoxConfig::default();
            reloaded.routing.min_free_ram_mb = 12_288;
            mgr_mcp.sync_policy_from_config(&reloaded);
            let err_b = mgr_mcp
                .check_cold_load_ram_admission_for(
                    &reloaded.local_engine,
                    "http://127.0.0.1:18997/v1",
                    "granite4:tiny-h",
                    false,
                    false,
                    None,
                    "comprimir contexto",
                )
                .unwrap_err()
                .to_string();
            assert!(err_b.contains("Proteção anti-crash"), "H4-B: got {err_b}");

            let _ = std::fs::remove_file(&launcher);
            let _ = std::fs::remove_file(&marker);
        }

        // 4. M1 (Corrupted / truncated IPC state file FAILS CLOSED instead of clearing managed_pid):
        {
            let ipc_path = std::env::temp_dir().join(format!(
                "equinox_c8_m1_corrupt_{}.lock",
                uuid::Uuid::new_v4()
            ));
            let state_path = CrossProcessGpuLock::state_path_for(&ipc_path);
            std::fs::write(&state_path, "{corrupted_truncated_json").unwrap();
            let err = CrossProcessGpuLock::acquire(Some(ipc_path.clone()), true)
                .await
                .err()
                .expect("M1: Corrupted state.json MUST fail closed!")
                .to_string();
            assert!(err.contains("corrompido") || err.contains("fail-closed"), "got: {err}");

            // Invalid version or managed_pid=0 also fails closed:
            std::fs::write(&state_path, r#"{"version":2,"lane":"managed_llama","managed_pid":0}"#).unwrap();
            assert!(
                CrossProcessGpuLock::acquire(Some(ipc_path.clone()), false).await.is_err(),
                "M1: managed_pid=0 MUST fail closed!"
            );
            let _ = std::fs::remove_file(&state_path);
            let _ = std::fs::remove_file(&ipc_path);
        }

        // 5. M6 (Offline explicit Ollama endpoint `127.0.0.2:11434` MUST NOT silently fall back to default `:11434`):
        {
            let mut cfg = crate::config::EquinoxConfig::default().local_engine;
            cfg.mode = "auto".into();
            cfg.endpoint = "http://127.0.0.2:11434/v1".into();
            cfg.primary_backend = Some("ollama".into());
            cfg.model = "qwen3.5:9b".into();
            let fake_backends = vec![
                DiscoveredBackend {
                    name: "configured".into(),
                    endpoint: "http://127.0.0.2:11434/v1".into(),
                    online: false,
                    models: vec![],
                    latency_ms: 5,
                    cred_fingerprint: 0,
                },
                DiscoveredBackend {
                    name: "ollama".into(),
                    endpoint: "http://127.0.0.1:11434/v1".into(),
                    online: true,
                    models: vec!["qwen3.5:9b".into()],
                    latency_ms: 5,
                    cred_fingerprint: 0,
                },
            ];
            assert!(
                LocalEngineManager::select_primary_online_backend(
                    &cfg,
                    &fake_backends,
                    "http://127.0.0.2:11434/v1",
                    true,
                )
                .is_none(),
                "M6: Offline explicit `127.0.0.2:11434/v1` MUST NOT fall back to default `127.0.0.1:11434/v1`!"
            );
            // Also verify `ensure_ready_scoped` on an offline custom-port Ollama fails cleanly without starting default:
            let dead_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let dead_p = dead_l.local_addr().unwrap().port();
            drop(dead_l);
            cfg.endpoint = format!("http://127.0.0.1:{dead_p}/v1");
            let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), None);
            let err = mgr.ensure_ready_scoped(&cfg, true, false).await.unwrap_err().to_string();
            assert!(err.contains(&dead_p.to_string()), "M6: Error should reference the explicit offline endpoint, got: {err}");
        }

        // 6. M8 (Multi-origin Ollama residency: Equinox loads on Origin A then Origin B ->
        //    eviction MUST reconcile BOTH A and B instead of forgetting A!):
        {
            let evicted_a = Arc::new(AtomicUsize::new(0));
            let evicted_b = Arc::new(AtomicUsize::new(0));
            let spawn_mock_ollama = |model_name: &'static str, ev_counter: Arc<AtomicUsize>| async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let unloaded = Arc::new(AtomicBool::new(false));
                let unloaded_c = unloaded.clone();
                let srv = tokio::spawn(async move {
                    loop {
                        let Ok((mut sock, _)) = listener.accept().await else { break };
                        let ev_c = ev_counter.clone();
                        let unl_c = unloaded_c.clone();
                        tokio::spawn(async move {
                            let mut buf = [0u8; 4096];
                            let n = sock.read(&mut buf).await.unwrap_or(0);
                            let req = String::from_utf8_lossy(&buf[..n]).to_string();
                            let resp = if req.starts_with("GET /api/ps") {
                                let body = if unl_c.load(Ordering::SeqCst) {
                                    r#"{"models":[]}"#.to_string()
                                } else {
                                    format!(r#"{{"models":[{{"name":"{model_name}"}}]}}"#)
                                };
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                    body.len(),
                                    body
                                )
                            } else if req.starts_with("POST /api/generate") {
                                ev_c.fetch_add(1, Ordering::SeqCst);
                                unl_c.store(true, Ordering::SeqCst);
                                let body = r#"{"done":true}"#;
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                    body.len(),
                                    body
                                )
                            } else {
                                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string()
                            };
                            let _ = sock.write_all(resp.as_bytes()).await;
                        });
                    }
                });
                (format!("http://{addr}"), srv)
            };

            let (origin_a, srv_a) = spawn_mock_ollama("model-a", evicted_a.clone()).await;
            let (origin_b, srv_b) = spawn_mock_ollama("model-b", evicted_b.clone()).await;
            let cfg = crate::config::EquinoxConfig::default().local_engine;
            let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), None);
            {
                let mut w = mgr.residency_lock.write().await;
                w.owned_ollama_models.insert((origin_a.clone(), "model-a".into()));
                w.owned_ollama_models.insert((origin_b.clone(), "model-b".into()));
                w.last_known_ollama_origin = Some(origin_b.clone());
                let total = mgr.evict_and_reconcile_owned_ollama(&cfg, &mut w).await.unwrap();
                assert_eq!(total, 2, "M8: Transition MUST evict BOTH Ollama Origin A and Origin B!");
                assert!(w.owned_ollama_models.is_empty());
            }
            assert_eq!(evicted_a.load(Ordering::SeqCst), 1, "M8: Origin A MUST be evicted!");
            assert_eq!(evicted_b.load(Ordering::SeqCst), 1, "M8: Origin B MUST be evicted!");
            srv_a.abort();
            srv_b.abort();
        }
    }

    #[tokio::test]
    async fn cycle9_exact_counterexample_regressions() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1. F-H03 (Nested `/Team/api/v1` vs sibling `/Team/v1` sharing identical model tag):
        //    Loading through `/Team/api/v1` MUST record ownership against `/Team/api` (NEVER `/Team`!)
        //    and eviction MUST hit `/Team/api/api/generate` with ZERO eviction against `/Team/api/generate`!
        {
            let nested_evicts = Arc::new(AtomicUsize::new(0));
            let sibling_evicts = Arc::new(AtomicUsize::new(0));
            let ne_c = nested_evicts.clone();
            let se_c = sibling_evicts.clone();
            let nested_loaded = Arc::new(AtomicBool::new(false));
            let nl_c = nested_loaded.clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    let ne_c = ne_c.clone();
                    let se_c = se_c.clone();
                    let nl_c = nl_c.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 8192];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let first = req.lines().next().unwrap_or("");
                        let resp = if first.starts_with("GET /Team/api/v1/models") {
                            let body = r#"{"data":[{"id":"shared:7b"}]}"#;
                            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                        } else if first.starts_with("GET /Team/api/api/ps") {
                            let body = if nl_c.load(Ordering::SeqCst) {
                                r#"{"models":[{"name":"shared:7b"}]}"#
                            } else {
                                r#"{"models":[]}"#
                            };
                            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                        } else if first.starts_with("POST /Team/api/api/chat") {
                            nl_c.store(true, Ordering::SeqCst);
                            let body = r#"{"message":{"content":"ok"},"prompt_eval_count":1,"eval_count":1}"#;
                            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                        } else if first.starts_with("POST /Team/api/api/generate") {
                            ne_c.fetch_add(1, Ordering::SeqCst);
                            nl_c.store(false, Ordering::SeqCst);
                            let body = r#"{"done":true}"#;
                            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                        } else if first.starts_with("POST /Team/api/generate") {
                            se_c.fetch_add(1, Ordering::SeqCst);
                            let body = r#"{"done":true}"#;
                            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                        } else {
                            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string()
                        };
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });

            let mut cfg = crate::config::EquinoxConfig::default().local_engine;
            cfg.set_primary_endpoint_with_backend(
                format!("http://{addr}/Team/api/v1"),
                Some("external"),
                Some("ollama"),
            );
            cfg.model = "shared:7b".into();
            let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), None)
                .with_ram_available_override_mb(65_536);
            let msgs = vec![json!({"role":"user","content":"ping"})];
            let _ = mgr.chat_loopback_only(&cfg, &msgs, None, 0.0, 16).await.unwrap();
            {
                let r = mgr.residency_lock.read().await;
                let expected_base = format!("http://{addr}/Team/api");
                assert!(
                    r.owned_ollama_models.contains(&(expected_base.clone(), "shared:7b".into())),
                    "F-H03: Ownership MUST be recorded under `/Team/api`, got: {:?}",
                    r.owned_ollama_models
                );
                assert!(
                    !r.owned_ollama_models.contains(&(format!("http://{addr}/Team"), "shared:7b".into())),
                    "F-H03: Ownership MUST NEVER leak to stripped `/Team`!"
                );
            }
            {
                let mut w = mgr.residency_lock.write().await;
                let ev = mgr.evict_and_reconcile_owned_ollama(&cfg, &mut w).await.unwrap();
                assert_eq!(ev, 1);
            }
            assert_eq!(nested_evicts.load(Ordering::SeqCst), 1, "F-H03: Eviction MUST hit `/Team/api/api/generate`!");
            assert_eq!(sibling_evicts.load(Ordering::SeqCst), 0, "F-H03: Sibling `/Team/api/generate` MUST receive ZERO evictions!");
            srv.abort();
        }

        // 2. F-H04 (Queued regular chat & Arena external guard MUST recheck live RAM policy AFTER acquiring guard):
        {
            let chat_hits = Arc::new(AtomicUsize::new(0));
            let ch_c = chat_hits.clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    let ch_c = ch_c.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let first = req.lines().next().unwrap_or("");
                        let resp = if first.starts_with("GET /v1/models") {
                            let body = r#"{"data":[{"id":"granite4:tiny-h"}]}"#;
                            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                        } else if first.starts_with("GET /api/ps") {
                            let body = r#"{"models":[]}"#;
                            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                        } else {
                            ch_c.fetch_add(1, Ordering::SeqCst);
                            let body = r#"{"message":{"content":"ok"}}"#;
                            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                        };
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });

            let origin = format!("http://{addr}");
            let mut cfg = crate::config::EquinoxConfig::default().local_engine;
            cfg.set_primary_endpoint_with_backend(format!("{origin}/v1"), Some("external"), Some("ollama"));
            cfg.model = "granite4:tiny-h".into();
            let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), Some(origin.clone()))
                .with_ram_available_override_mb(6144);

            // Hold residency write lock -> chat passes initial pre-guard check at 3 GiB reserve, then blocks on guard!
            let hold = mgr.residency_lock.write().await;
            let mgr_chat = mgr.clone();
            let cfg_chat = cfg.clone();
            let chat_task = tokio::spawn(async move {
                let msgs = vec![json!({"role":"user","content":"hi"})];
                mgr_chat.chat_loopback_only(&cfg_chat, &msgs, None, 0.0, 16).await
            });
            tokio::time::sleep(Duration::from_millis(80)).await;
            // Operator raises reserve to 12 GiB while chat is queued!
            mgr.set_min_free_ram_mb(12_288);
            drop(hold);
            let err_chat = chat_task.await.unwrap().unwrap_err().to_string();
            assert!(
                err_chat.contains("Proteção anti-crash"),
                "F-H04: Queued chat MUST re-enforce raised 12 GiB reserve post-guard! got: {err_chat}"
            );
            assert_eq!(chat_hits.load(Ordering::SeqCst), 0, "F-H04: ZERO chat request may be dispatched after post-guard rejection!");

            // Same check for `acquire_external_ollama_guard` (Arena):
            mgr.set_min_free_ram_mb(3072);
            let hold2 = mgr.residency_lock.write().await;
            let mgr_arena = mgr.clone();
            let origin_arena = origin.clone();
            let arena_task = tokio::spawn(async move {
                mgr_arena
                    .acquire_external_ollama_guard(&origin_arena, "granite4:tiny-h")
                    .await
                    .map(|_| ())
            });
            tokio::time::sleep(Duration::from_millis(80)).await;
            mgr.set_min_free_ram_mb(12_288);
            drop(hold2);
            let err_arena = arena_task.await.unwrap().unwrap_err().to_string();
            assert!(
                err_arena.contains("Proteção anti-crash"),
                "F-H04: Queued Arena guard MUST re-enforce raised 12 GiB reserve post-guard! got: {err_arena}"
            );
            srv.abort();
        }

        // 3. F-M01 (Crash-between-spawn-and-publish fault injection):
        //    Dead owner left `startup_pending_owner_pid` while an orphan `llama-server` is alive -> FAIL CLOSED!
        {
            let ipc_path = std::env::temp_dir().join(format!(
                "equinox_c9_fm01_{}.lock",
                uuid::Uuid::new_v4()
            ));
            let state_path = CrossProcessGpuLock::state_path_for(&ipc_path);
            std::fs::write(
                &state_path,
                serde_json::to_vec(&GpuIpcStateRecord {
                    version: 2,
                    lane: "managed_llama".into(),
                    managed_pid: None,
                    startup_pending_owner_pid: Some(999_991), // dead owner PID that crashed mid-spawn
                    startup_pending_bin_name: None,
                    unresolved_ollama_origins: vec![],
                    state_revision: 1,
                    ollama_origin_generations: std::collections::BTreeMap::new(),
                    owned_ollama_models: vec![],
                    state_nonce: None,
                    state_chain_id: None,
                    last_magnitude_used_unix_secs: None,
                    last_magnitude_origin: None,
                    last_magnitude_model: None,
                    unresolved_magnitude_origins: vec![],
                })
                .unwrap(),
            )
            .unwrap();
            let cfg = crate::config::EquinoxConfig::default().local_engine;
            let mgr_orphan = LocalEngineManager::new_for_test(&cfg, Some(16_384), None)
                .with_ipc_lock_path(ipc_path.clone())
                .with_orphan_llama_override(true);
            let err = mgr_orphan
                .acquire_gpu_residency_guard(
                    &cfg,
                    "http://127.0.0.1:10100/inference/v1",
                    ActiveGpuLane::Magnitude,
                    "qwen3-coder-30b-a3b",
                )
                .await
                .err()
                .expect("F-M01: Interrupted startup with live orphan llama-server MUST fail closed!")
                .to_string();
            assert!(err.contains("999991") && err.contains("órfã"), "got: {err}");
            let _ = std::fs::remove_file(&state_path);
            let _ = std::fs::remove_file(&ipc_path);
        }

        // 4. F-M05 (Offline explicit custom-port Ollama in `mode = "auto"` with competing online backend
        //    AND retained `model_path` MUST NOT fall through to competing backend OR managed startup!):
        {
            let competing_hits = Arc::new(AtomicUsize::new(0));
            let ch_c = competing_hits.clone();
            let comp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let comp_addr = comp_listener.local_addr().unwrap();
            let comp_srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = comp_listener.accept().await else { break };
                    let ch_c = ch_c.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        ch_c.fetch_add(1, Ordering::SeqCst);
                        let body = r#"{"data":[{"id":"qwen3.5:9b"}]}"#;
                        let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body);
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });

            let dead_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let dead_p = dead_l.local_addr().unwrap().port();
            drop(dead_l);

            let mut cfg = crate::config::EquinoxConfig::default().local_engine;
            cfg.mode = "auto".into();
            cfg.primary_backend = Some("ollama".into());
            cfg.endpoint = format!("http://127.0.0.1:{dead_p}/Team/v1");
            cfg.model = "qwen3.5:9b".into();
            cfg.model_path = Some("Z:/retained_old/qwen4.gguf".into());
            let fake_backends = vec![
                DiscoveredBackend {
                    name: "configured".into(),
                    endpoint: cfg.endpoint.clone(),
                    online: false,
                    models: vec![],
                    latency_ms: 5,
                    cred_fingerprint: 0,
                },
                DiscoveredBackend {
                    name: "lm-studio".into(),
                    endpoint: format!("http://{comp_addr}/v1"),
                    online: true,
                    models: vec!["qwen3.5:9b".into()],
                    latency_ms: 5,
                    cred_fingerprint: 0,
                },
            ];
            assert!(
                LocalEngineManager::select_primary_online_backend(&cfg, &fake_backends, &cfg.endpoint, true)
                    .is_none(),
                "F-M05: Offline custom-port primary_backend=ollama in auto mode MUST NOT fall through to competing backend!"
            );
            let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), None);
            let err = mgr.ensure_ready_scoped(&cfg, true, false).await.unwrap_err().to_string();
            assert!(
                err.contains(&dead_p.to_string()) && !err.contains("llama-server"),
                "F-M05: Offline custom-port Ollama MUST fail cleanly without managed fallback! got: {err}"
            );
            assert_eq!(competing_hits.load(Ordering::SeqCst), 0);
            comp_srv.abort();
        }

        // 5. F-M07 (Failed multi-origin reconciliation on Origin A MUST NOT forget Origin A on retry!):
        {
            let ps_a_hits = Arc::new(AtomicUsize::new(0));
            let ps_a_c = ps_a_hits.clone();
            let a_fail_evict = Arc::new(AtomicBool::new(true));
            let af_c = a_fail_evict.clone();
            let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr_a = listener_a.local_addr().unwrap();
            let srv_a = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener_a.accept().await else { break };
                    let ps_a_c = ps_a_c.clone();
                    let af_c = af_c.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let resp = if req.starts_with("GET /api/ps") {
                            ps_a_c.fetch_add(1, Ordering::SeqCst);
                            let body = r#"{"models":[{"name":"model-a"}]}"#;
                            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                        } else if req.starts_with("POST /api/generate") && af_c.load(Ordering::SeqCst) {
                            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n".to_string()
                        } else {
                            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_string()
                        };
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });

            let origin_a = format!("http://{addr_a}");
            let mut mag_cfg = crate::config::EquinoxConfig::default().local_engine;
            mag_cfg.mode = "external".into();
            mag_cfg.endpoint = "http://127.0.0.1:10100/inference/v1".into();
            let mgr = LocalEngineManager::new_for_test(&mag_cfg, Some(16_384), None);
            {
                let mut w = mgr.residency_lock.write().await;
                w.owned_ollama_models.insert((origin_a.clone(), "model-a".into()));
                w.last_known_ollama_origin = Some("http://127.0.0.1:19999".into()); // different B is last known!
                // Attempt 1: eviction of A fails, A's ownership is cleared, BUT A stays in `unresolved_ollama_origins`!
                assert!(mgr.evict_and_reconcile_owned_ollama(&mag_cfg, &mut w).await.is_err());
                assert!(w.owned_ollama_models.is_empty());
                assert!(w.unresolved_ollama_origins.contains(&origin_a));

                // Attempt 2 (retry after config switched to Magnitude): MUST STILL probe A and fail closed!
                let retry_err = mgr
                    .evict_and_reconcile_owned_ollama(&mag_cfg, &mut w)
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(
                    retry_err.contains("model-a"),
                    "F-M07: Retry MUST NOT forget unresolved Origin A! got: {retry_err}"
                );
                // F-M07 Cycle 10: Gateway A stops accepting connections while runner may still be in VRAM!
                // Retry MUST FAIL CLOSED and RETAIN `origin_a` in `unresolved_ollama_origins`!
                srv_a.abort();
                tokio::time::sleep(Duration::from_millis(40)).await;
                let offline_retry_err = mgr
                    .evict_and_reconcile_owned_ollama(&mag_cfg, &mut w)
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(
                    offline_retry_err.contains("inacessível") || offline_retry_err.contains("fail-closed"),
                    "F-M07: Unreachable previously-unresolved Origin A MUST fail closed! got: {offline_retry_err}"
                );
                assert!(
                    w.unresolved_ollama_origins.contains(&origin_a),
                    "F-M07: Unreachable unresolved Origin A MUST remain tracked in unresolved_ollama_origins!"
                );
            }
            assert!(
                ps_a_hits.load(Ordering::SeqCst) >= 2,
                "F-M07: Origin A MUST be probed again on retry!"
            );
        }

        // 6. Cycle 10 F-H04 (Warm-to-cold queued transition with mutable `/api/ps` mock):
        // Warm model populates 5s cache -> Request 2 waits on cross-process IPC lock -> externally evicted
        // (`/api/ps` flips to `[]`) + RAM reserve raised -> Request 2 MUST re-probe live `/api/ps` and REJECT!
        {
            let warm_flag = Arc::new(AtomicBool::new(true));
            let wf_c = warm_flag.clone();
            let chat_hits = Arc::new(AtomicUsize::new(0));
            let ch_c = chat_hits.clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    let wf_c = wf_c.clone();
                    let ch_c = ch_c.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let resp = if req.starts_with("GET /v1/models") {
                            let body = r#"{"data":[{"id":"warm-model:7b"}]}"#;
                            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                        } else if req.starts_with("GET /api/ps") {
                            let body = if wf_c.load(Ordering::SeqCst) {
                                r#"{"models":[{"name":"warm-model:7b"}]}"#
                            } else {
                                r#"{"models":[]}"#
                            };
                            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                        } else if req.starts_with("POST /api/chat") {
                            ch_c.fetch_add(1, Ordering::SeqCst);
                            let body = r#"{"model":"warm-model:7b","message":{"role":"assistant","content":"ok"},"prompt_eval_count":5,"eval_count":2}"#;
                            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                        } else {
                            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string()
                        };
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });

            let lock_dir = std::env::temp_dir().join(format!("equinox_c10_fh04_{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&lock_dir).unwrap();
            let lock_path = lock_dir.join("gpu_residency.lock");
            let mut cfg = crate::config::EquinoxConfig::default().local_engine;
            cfg.set_primary_endpoint_with_backend(format!("http://{addr}/v1"), Some("auto"), Some("ollama"));
            cfg.model = "warm-model:7b".into();
            let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), Some(format!("http://{addr}")))
                .with_ipc_lock_path(lock_path.clone())
                .with_ram_available_override_mb(6_144);
            mgr.set_min_free_ram_mb(3_072);

            // Step 1: Warm turn succeeds & populates the 5s residency cache!
            let msgs = vec![json!({"role": "user", "content": "hi"})];
            let _ = mgr.chat_loopback_only(&cfg, &msgs, None, 0.1, 32).await.unwrap();
            assert_eq!(chat_hits.load(Ordering::SeqCst), 1);

            // Step 2: Hold cross-process exclusive IPC lock so Request 2 blocks right on the fast path!
            let holder = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true).await.unwrap().unwrap();
            let mgr_q = mgr.clone();
            let cfg_q = cfg.clone();
            let msgs_q = msgs.clone();
            let req2 = tokio::spawn(async move {
                mgr_q.chat_loopback_only(&cfg_q, &msgs_q, None, 0.1, 32).await
            });
            tokio::time::sleep(Duration::from_millis(60)).await;
            // Step 3: While Request 2 is waiting on the lock (inside 5s cache TTL!), evict model externally & raise reserve!
            warm_flag.store(false, Ordering::SeqCst);
            mgr.set_min_free_ram_mb(12_288);
            drop(holder);

            let err2 = req2.await.unwrap().unwrap_err().to_string();
            assert!(
                err2.to_ascii_lowercase().contains("ram"),
                "F-H04: Queued warm-to-cold request MUST re-probe live /api/ps after lock & reject cold load! got: {err2}"
            );
            assert_eq!(
                chat_hits.load(Ordering::SeqCst),
                1,
                "F-H04: Rejected warm-to-cold request MUST NOT dispatch /api/chat!"
            );
            srv.abort();
            let _ = std::fs::remove_dir_all(&lock_dir);
        }

        // 7. Cycle 10 F-M01 (24 GiB cold Ollama transition MUST preserve foreign startup-pending marker & custom bin name!):
        {
            let lock_dir = std::env::temp_dir().join(format!("equinox_c10_fm01_{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&lock_dir).unwrap();
            let lock_path = lock_dir.join("gpu_residency.lock");
            {
                let mut lk = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true).await.unwrap().unwrap();
                lk.write_state_with_pending(
                    ActiveGpuLane::ManagedLlama,
                    None,
                    Some(999_999_991),
                    Some("llama-custom.exe".into()),
                )
                .unwrap();
            }
            // Non-exclusive 24 GiB GPU cold Ollama transition runs:
            let mut ol_cfg = crate::config::EquinoxConfig::default().local_engine;
            ol_cfg.set_primary_endpoint_with_backend("http://127.0.0.1:18099/v1".into(), Some("auto"), Some("ollama"));
            ol_cfg.model = "qwen3.5:9b".into();
            let mgr_24g = LocalEngineManager::new_for_test(&ol_cfg, Some(24_576), None)
                .with_ipc_lock_path(lock_path.clone())
                .with_orphan_llama_override(true);
            let _g = mgr_24g
                .acquire_gpu_residency_guard(&ol_cfg, &ol_cfg.endpoint, ActiveGpuLane::Ollama, &ol_cfg.model)
                .await
                .unwrap();
            drop(_g);

            // Inspect persisted state: foreign pending owner & custom bin name MUST still be intact!
            let after_lk = CrossProcessGpuLock::acquire(Some(lock_path.clone()), false).await.unwrap().unwrap();
            assert_eq!(after_lk.observed_startup_pending_owner_pid, Some(999_999_991));
            assert_eq!(after_lk.observed_startup_pending_bin_name.as_deref(), Some("llama-custom.exe"));
            let guard_err = mgr_24g
                .guard_foreign_managed_owner_with_pending(
                    after_lk.observed_managed_pid,
                    after_lk.observed_startup_pending_owner_pid,
                    after_lk.observed_startup_pending_bin_name.as_deref(),
                    None,
                    "iniciar outro gerenciado",
                )
                .unwrap_err()
                .to_string();
            assert!(
                guard_err.contains("llama-custom.exe"),
                "F-M01: Subsequent managed check MUST fail closed referencing custom binary! got: {guard_err}"
            );
            drop(after_lk);
            let _ = std::fs::remove_dir_all(&lock_dir);
        }

        // 8. Cycle 10 F-M06 (`try_start_ollama_at` MUST NOT spawn on HTTP 401/500!):
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        let _ = sock.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n").await;
                    });
                }
            });
            let cfg = crate::config::EquinoxConfig::default().local_engine;
            let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), None);
            assert!(
                !mgr.try_start_ollama_at(&format!("http://{addr}")).await,
                "F-M06: HTTP 401 on /api/tags MUST return false without spawning ollama serve!"
            );
            srv.abort();
        }

        // 9. Cycle 10 N-M02 (Dual-lane shared endpoint with valid primary token & invalid coder token ->
        //    `status == "ready"` AND `coder_ready == false`!):
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let req_lower = req.to_ascii_lowercase();
                        let resp = if req_lower.contains("authorization: bearer primary-ok-token") {
                            let body = r#"{"data":[{"id":"shared-primary"},{"id":"shared-coder"}]}"#;
                            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                        } else {
                            "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".to_string()
                        };
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });

            let mut cfg = crate::config::EquinoxConfig::default().local_engine;
            cfg.mode = "external".into();
            cfg.endpoint = format!("http://{addr}/v1");
            cfg.model = "shared-primary".into();
            cfg.api_key = Some("primary-ok-token".into());
            cfg.coder_endpoint = Some(format!("http://{addr}/v1"));
            cfg.coder_backend = Some("custom".into());
            cfg.coder_model = Some("shared-coder".into());
            cfg.coder_api_key = Some("bad-coder-token".into());

            let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), None);
            let st = mgr.status(&cfg).await;
            assert_eq!(st.status, "ready", "N-M02: Primary lane with valid bearer token should be ready!");
            assert!(
                !st.coder_ready,
                "N-M02: Coder lane sharing endpoint with unauthorized bearer token MUST report coder_ready=false!"
            );
            assert!(
                !st.coder_online && !st.coder_model_present,
                "C10-M03: Unauthorized coder lane MUST report coder_online=false & coder_model_present=false!"
            );
            srv.abort();
        }

        // 10. Cycle 11 C10-M03 (Anonymous candidate on SAME configured endpoint MUST NOT bypass invalid bearer token!):
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                        let resp = if req.contains("authorization: bearer ") {
                            "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".to_string()
                        } else {
                            let body = r#"{"data":[{"id":"anon-model"}]}"#;
                            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                        };
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });

            let ep = format!("http://{addr}/v1");
            let mut cfg = crate::config::EquinoxConfig::default().local_engine;
            cfg.mode = "auto".into();
            cfg.endpoint = ep.clone();
            cfg.model = "anon-model".into();
            cfg.api_key = Some("invalid-bearer-token".into());

            let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), None)
                .with_test_extra_anon_candidate("ollama", ep.clone());
            let st = mgr.status(&cfg).await;
            assert_ne!(
                st.status, "ready",
                "C10-M03: Anonymous candidate on same endpoint MUST NOT bypass invalid configured bearer token!"
            );
            assert!(
                mgr.ensure_ready_scoped(&cfg, true, false).await.is_err(),
                "C10-M03: ensure_ready_scoped MUST reject anonymous fallback when configured credential failed!"
            );
            srv.abort();
        }

        // 11. Cycle 11 C10-M04 (Unresolved Ollama origins MUST persist across restart/new manager via IPC
        //     and purge obsolete external ownership once verified empty!):
        {
            let lock_dir = std::env::temp_dir().join(format!("equinox_c11_m04_{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&lock_dir).unwrap();
            let lock_path = lock_dir.join("gpu_residency.lock");

            let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr_a = listener_a.local_addr().unwrap();
            let origin_a = format!("http://{addr_a}");
            let srv_a = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener_a.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        let _ = sock.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n").await;
                    });
                }
            });

            let mut mag_cfg = crate::config::EquinoxConfig::default().local_engine;
            mag_cfg.mode = "external".into();
            mag_cfg.endpoint = "http://127.0.0.1:10100/inference/v1".into();
            mag_cfg.model = "qwen3-coder-30b-a3b".into();

            {
                let mgr_a = LocalEngineManager::new_for_test(&mag_cfg, Some(16_384), Some(origin_a.clone()))
                    .with_ipc_lock_path(lock_path.clone());
                {
                    let mut w = mgr_a.residency_lock.write().await;
                    w.owned_ollama_models.insert((origin_a.clone(), "m-persist".into()));
                    w.externally_owned_ollama_models.insert((origin_a.clone(), "stale-ext".into()));
                }
                let mut w = mgr_a.residency_lock.write().await;
                let mut ipc = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true).await.unwrap();
                let err1 = mgr_a
                    .evict_and_reconcile_owned_ollama_with_ipc(&mag_cfg, &mut w, ipc.as_mut())
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(err1.contains("500") || err1.contains("WDDM"));
            }

            srv_a.abort();
            tokio::time::sleep(Duration::from_millis(60)).await;

            // Brand-new Manager B (fresh in-memory state, SAME IPC lock path, NO ollama_base_override!)
            {
                let mgr_b = LocalEngineManager::new_for_test(&mag_cfg, Some(16_384), None)
                    .with_ipc_lock_path(lock_path.clone());
                let mut w = mgr_b.residency_lock.write().await;
                let mut ipc = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true).await.unwrap();
                let err2 = mgr_b
                    .evict_and_reconcile_owned_ollama_with_ipc(&mag_cfg, &mut w, ipc.as_mut())
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(
                    err2.contains("inacessível") || err2.contains("fail-closed"),
                    "C10-M04: Fresh restarted manager MUST inherit persisted unresolved origin & fail closed when offline! got: {err2}"
                );
                assert!(w.unresolved_ollama_origins.contains(&origin_a));
            }

            let listener_ok = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr_ok = listener_ok.local_addr().unwrap();
            let origin_ok = format!("http://{addr_ok}");
            let srv_ok = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener_ok.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        let body = r#"{"models":[]}"#;
                        let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body);
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });
            let lock_path_ok = lock_dir.join("gpu_residency_ok.lock");
            {
                let mgr_c = LocalEngineManager::new_for_test(&mag_cfg, Some(16_384), Some(origin_ok.clone()))
                    .with_ipc_lock_path(lock_path_ok.clone());
                {
                    let mut w = mgr_c.residency_lock.write().await;
                    w.unresolved_ollama_origins.insert(origin_ok.clone());
                    w.externally_owned_ollama_models.insert((origin_ok.clone(), "obsolete-ext".into()));
                }
                let mut w = mgr_c.residency_lock.write().await;
                let mut ipc = CrossProcessGpuLock::acquire(Some(lock_path_ok.clone()), true).await.unwrap();
                mgr_c
                    .evict_and_reconcile_owned_ollama_with_ipc(&mag_cfg, &mut w, ipc.as_mut())
                    .await
                    .unwrap();
                assert!(!w.unresolved_ollama_origins.contains(&origin_ok));
                assert!(
                    w.externally_owned_ollama_models.is_empty(),
                    "C10-M04: Verified-empty reconciliation MUST purge obsolete external ownership!"
                );
            }
            let lk_check = CrossProcessGpuLock::acquire(Some(lock_path_ok.clone()), false).await.unwrap().unwrap();
            assert!(lk_check.observed_unresolved_ollama_origins.is_empty());
            drop(lk_check);
            srv_ok.abort();
            let _ = std::fs::remove_dir_all(&lock_dir);
        }

        // 12. Cycle 11 C10-M05 (External client loads model between initial ConfirmedAbsent probe and
        //     post-lock live /api/ps probe -> Equinox MUST classify as external & NEVER evict it!):
        {
            let ps_calls = Arc::new(AtomicUsize::new(0));
            let unload_hits = Arc::new(AtomicUsize::new(0));
            let ps_c = ps_calls.clone();
            let ul_c = unload_hits.clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let origin = format!("http://{addr}");
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    let ps_c = ps_c.clone();
                    let ul_c = ul_c.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 8192];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let body = if req.starts_with("GET /v1/models") {
                            r#"{"data":[{"id":"ext-raced:7b"}]}"#.to_string()
                        } else if req.starts_with("GET /api/ps") {
                            let call_num = ps_c.fetch_add(1, Ordering::SeqCst);
                            if call_num < 2 {
                                r#"{"models":[]}"#.to_string()
                            } else {
                                r#"{"models":[{"name":"ext-raced:7b"}]}"#.to_string()
                            }
                        } else if req.starts_with("POST /api/generate") && req.contains("keep_alive") {
                            ul_c.fetch_add(1, Ordering::SeqCst);
                            r#"{"done":true}"#.to_string()
                        } else {
                            r#"{"message":{"role":"assistant","content":"ok"},"prompt_eval_count":5,"eval_count":5}"#.to_string()
                        };
                        let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body);
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });

            let mut ol_cfg = crate::config::EquinoxConfig::default().local_engine;
            ol_cfg.mode = "external".into();
            ol_cfg.primary_backend = Some("ollama".into());
            ol_cfg.endpoint = format!("{origin}/v1");
            ol_cfg.model = "ext-raced:7b".into();
            let mgr = LocalEngineManager::new_for_test(&ol_cfg, Some(16_384), Some(origin.clone()))
                .with_ram_available_override_mb(24_000);
            let msgs = vec![json!({"role":"user","content":"ping"})];
            mgr.chat_scoped(&ol_cfg, &msgs, None, 0.0, 32, true, false)
                .await
                .unwrap();

            {
                let r = mgr.residency_lock.read().await;
                assert!(
                    !r.owned_ollama_models.contains(&(origin.clone(), "ext-raced:7b".into())),
                    "C10-M05: Externally-loaded model observed on post-lock probe MUST NOT be claimed as Equinox-owned!"
                );
                assert!(
                    r.externally_owned_ollama_models.contains(&(origin.clone(), "ext-raced:7b".into())),
                    "C10-M05: Externally-loaded model observed on post-lock probe MUST be recorded as external!"
                );
            }
            {
                let mut w = mgr.residency_lock.write().await;
                let ev_err = mgr
                    .evict_and_reconcile_owned_ollama_with_ipc(&ol_cfg, &mut w, None)
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(ev_err.contains("ext-raced:7b") || ev_err.contains("externo") || ev_err.contains("WDDM"));
            }
            assert_eq!(
                unload_hits.load(Ordering::SeqCst),
                0,
                "C10-M05: Equinox MUST NEVER issue keep_alive=0 against an externally loaded model!"
            );
            srv.abort();
        }

        // 13. Cycle 11 Coverage Closures:
        //     (a) F-M01 real custom-executable OS discovery (NO orphan override!)
        //     (b) F-M06 default-port-eligible HTTP 401 zero spawn attempts!
        {
            let self_exe_name = std::env::current_exe()
                .ok()
                .and_then(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_string))
                .expect("current test executable name");
            assert!(
                has_live_managed_process(Some(&self_exe_name)),
                "F-M01: Real OS scanner MUST detect live custom executable `{self_exe_name}` without override!"
            );
            assert!(
                !has_live_managed_process(Some("equinox_definitely_not_running_custom_bin_9911.exe")),
                "F-M01: Real OS scanner MUST NOT report nonexistent custom binary as alive!"
            );

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        let _ = sock.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n").await;
                    });
                }
            });
            let cfg = crate::config::EquinoxConfig::default().local_engine;
            let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), None)
                .with_test_default_ollama_spawn_eligible(true);
            assert!(!mgr.try_start_ollama_at(&format!("http://{addr}")).await);
            assert_eq!(
                mgr.ollama_spawn_attempt_count(),
                0,
                "F-M06: Default-origin-eligible HTTP 401 MUST record ZERO ollama serve spawn attempts!"
            );
            srv.abort();
        }

        // Magnitude auto-start origin validation & F-M06 no-spawn-on-401/500 guard
        {
            assert!(LocalEngineManager::is_default_magnitude_origin("http://127.0.0.1:10100"));
            assert!(LocalEngineManager::is_default_magnitude_origin("http://127.0.0.1:10100/inference/v1"));
            assert!(LocalEngineManager::is_default_magnitude_origin("http://localhost:10100/inference/v1"));
            assert!(!LocalEngineManager::is_default_magnitude_origin("http://127.0.0.1:10101/inference/v1"));
            assert!(!LocalEngineManager::is_default_magnitude_origin("http://127.0.0.1:10100/custom/v1"));
            assert!(!LocalEngineManager::is_default_magnitude_origin("https://evil.example.com:10100/inference/v1"));

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    tokio::spawn(async move {
                        use tokio::io::{AsyncReadExt, AsyncWriteExt};
                        let mut buf = [0u8; 1024];
                        let _ = sock.read(&mut buf).await;
                        let _ = sock.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n").await;
                    });
                }
            });
            let cfg = crate::config::EquinoxConfig::default().local_engine;
            let mgr = LocalEngineManager::new_for_test(&cfg, Some(16_384), None)
                .with_test_default_magnitude_spawn_eligible(true);
            assert!(!mgr.try_start_magnitude_at(&format!("http://{addr}")).await);
            assert_eq!(
                mgr.magnitude_spawn_attempt_count(),
                0,
                "Magnitude HTTP 500 MUST record ZERO spawn attempts!"
            );
            srv.abort();
        }

        // 14. Cycle 12 C11-M03: `coder_model_present` MUST use explicit inventory membership and
        //     NEVER report `true` for an unrelated model `[different-model]` on LM Studio!
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        let body = r#"{"data":[{"id":"different-model"}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });
            let mut lms_cfg = crate::config::EquinoxConfig::default().local_engine;
            lms_cfg.mode = "external".into();
            lms_cfg.endpoint = format!("http://{addr}/v1");
            lms_cfg.model = "different-model".into();
            lms_cfg.coder_endpoint = Some(format!("http://{addr}/v1"));
            lms_cfg.coder_backend = Some("lm-studio".into());
            lms_cfg.coder_model = Some("requested-model".into());
            let mgr = LocalEngineManager::new_for_test(&lms_cfg, Some(16_384), None);
            let st = mgr.status_scoped(&lms_cfg, true).await;
            assert!(st.coder_online, "C11-M03: LM Studio endpoint should be online");
            assert!(
                !st.coder_model_present,
                "C11-M03: `coder_model_present` MUST be false when `/models` only lists `[different-model]`!"
            );
            assert!(
                !st.coder_ready,
                "C11-M03: `coder_ready` MUST be false when requested coder model is absent!"
            );
            assert!(!st.coder_lazy_load_capable);
            srv.abort();
        }

        // 15. Cycle 12 C11-M04: Primary + coder sharing the SAME authenticated Magnitude endpoint
        //     and token MUST preserve `/models` inventory via credential-qualified lookup despite
        //     deduplication dropping the `coder-lane` label!
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req_lower = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                        let resp = if req_lower.contains("authorization: bearer mag-shared-secret") {
                            let body = r#"{"data":[{"id":"qwen3-coder-30b-a3b"},{"id":"mag-mini"}]}"#;
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            )
                        } else {
                            "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".to_string()
                        };
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });
            let shared_ep = format!("http://{addr}/inference/v1");
            let mut mag_cfg = crate::config::EquinoxConfig::default().local_engine;
            mag_cfg.mode = "external".into();
            mag_cfg.endpoint = shared_ep.clone();
            mag_cfg.model = "qwen3-coder-30b-a3b".into();
            mag_cfg.api_key = Some("mag-shared-secret".into());
            mag_cfg.coder_endpoint = Some(shared_ep.clone());
            mag_cfg.coder_backend = Some("magnitude".into());
            mag_cfg.coder_model = Some("qwen3-coder-30b-a3b".into());
            mag_cfg.coder_api_key = None; // inherits primary api_key -> deduplicates to label "configured"!
            let mgr = LocalEngineManager::new_for_test(&mag_cfg, Some(16_384), None);
            let st = mgr.status_scoped(&mag_cfg, true).await;
            let (mag_b, mag_ep) =
                LocalEngineManager::find_magnitude_backend_for_config(&st.discovered_backends, &mag_cfg);
            assert_eq!(mag_ep, shared_ep);
            let mb = mag_b.expect("C11-M04: shared authenticated Magnitude backend MUST be found regardless of probe label!");
            assert!(mb.online);
            assert_eq!(mb.models.len(), 2, "C11-M04: Authenticated Magnitude inventory MUST NOT be empty!");
            assert!(st.coder_online && st.coder_model_present && st.coder_ready);
            srv.abort();
        }

        // 16. Cycle 12 C11-M05: Cross-process reconciliation MUST adopt authoritative IPC removals
        //     from Manager B instead of resurrecting cleared origin X from Manager A's stale memory!
        {
            let lock_dir = std::env::temp_dir().join(format!("equinox_c12_m05_{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&lock_dir).unwrap();
            let lock_path = lock_dir.join("gpu_residency.lock");

            let listener_x = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr_x = listener_x.local_addr().unwrap();
            let origin_x = format!("http://{addr_x}");
            let srv_x = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener_x.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        let body = r#"{"models":[]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });

            let mut mag_cfg = crate::config::EquinoxConfig::default().local_engine;
            mag_cfg.mode = "external".into();
            mag_cfg.endpoint = "http://127.0.0.1:10100/inference/v1".into();
            mag_cfg.model = "qwen3-coder-30b-a3b".into();

            // Manager A records unresolved origin X and persists to IPC state_revision=1
            let mgr_a = LocalEngineManager::new_for_test(&mag_cfg, Some(16_384), None)
                .with_ipc_lock_path(lock_path.clone());
            let ep_a = mgr_a.residency_lock.read().await.ownership_epoch;
            mgr_a
                .record_ollama_load_succeeded(&origin_x, "temp-model:7b", PreloadCheckState::ConfirmedAbsent, ep_a)
                .await
                .unwrap();
            assert!(mgr_a.residency_lock.read().await.unresolved_ollama_origins.contains(&origin_x));

            // Manager B acquires IPC lock, verifies X empty, and clears X from IPC (state_revision=2)
            let mgr_b = LocalEngineManager::new_for_test(&mag_cfg, Some(16_384), None)
                .with_ipc_lock_path(lock_path.clone());
            {
                let mut wb = mgr_b.residency_lock.write().await;
                let mut ipc_b = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true).await.unwrap();
                mgr_b
                    .evict_and_reconcile_owned_ollama_with_ipc(&mag_cfg, &mut wb, ipc_b.as_mut())
                    .await
                    .unwrap();
                assert!(!wb.unresolved_ollama_origins.contains(&origin_x));
            }

            // Now X goes offline! Manager A performs a transition while still holding stale in-memory X!
            srv_x.abort();
            tokio::time::sleep(Duration::from_millis(60)).await;
            {
                let mut wa = mgr_a.residency_lock.write().await;
                let mut ipc_a = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true).await.unwrap();
                mgr_a
                    .evict_and_reconcile_owned_ollama_with_ipc(&mag_cfg, &mut wa, ipc_a.as_mut())
                    .await
                    .expect("C11-M05: Manager A MUST adopt Manager B's authoritative removal of X and NOT resurrect offline X!");
                assert!(!wa.unresolved_ollama_origins.contains(&origin_x));
                assert!(wa.owned_ollama_models.is_empty());
            }
            let _ = std::fs::remove_dir_all(&lock_dir);
        }

        // 17. Cycle 12 C11-M06:
        //     (a) Inverse transition `ConfirmedExternal -> ConfirmedAbsent -> Equinox load` MUST claim ownership!
        //     (b) Vanished `AlreadyOwned` model followed by aborted load MUST purge stale owned entry!
        {
            let ps_phase = Arc::new(AtomicUsize::new(0)); // 0=resident (external), 1=absent
            let chat_fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let ps_p = ps_phase.clone();
            let cf = chat_fail.clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let origin = format!("http://{addr}");
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    let ps_p = ps_p.clone();
                    let cf = cf.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 8192];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let resp = if req.starts_with("GET /v1/models") {
                            let body = r#"{"data":[{"id":"flip-model:7b"}]}"#;
                            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                        } else if req.starts_with("GET /api/ps") {
                            let ph = ps_p.load(Ordering::SeqCst);
                            let body = if ph == 1 {
                                r#"{"models":[]}"#
                            } else {
                                r#"{"models":[{"name":"flip-model:7b"}]}"#
                            };
                            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                        } else if req.starts_with("POST /api/chat") {
                            if cf.load(Ordering::SeqCst) {
                                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n".to_string()
                            } else {
                                let body = r#"{"message":{"role":"assistant","content":"ok"},"prompt_eval_count":5,"eval_count":5}"#;
                                format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                            }
                        } else {
                            let body = r#"{"done":true}"#;
                            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                        };
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });

            let mut ol_cfg = crate::config::EquinoxConfig::default().local_engine;
            ol_cfg.mode = "external".into();
            ol_cfg.primary_backend = Some("ollama".into());
            ol_cfg.endpoint = format!("{origin}/v1");
            ol_cfg.model = "flip-model:7b".into();
            let mgr = LocalEngineManager::new_for_test(&ol_cfg, Some(16_384), Some(origin.clone()))
                .with_ram_available_override_mb(24_000);
            let msgs = vec![json!({"role":"user","content":"ping"})];

            // Step 1: Model is externally resident -> recorded as externally owned!
            mgr.chat_scoped(&ol_cfg, &msgs, None, 0.0, 32, true, true)
                .await
                .unwrap();
            assert!(mgr.residency_lock.read().await.externally_owned_ollama_models.contains(&(origin.clone(), "flip-model:7b".into())));

            // Step 2: External app unloads model -> post-lock probe observes ConfirmedAbsent -> Equinox loads it!
            ps_phase.store(1, Ordering::SeqCst);
            mgr.chat_scoped(&ol_cfg, &msgs, None, 0.0, 32, true, true)
                .await
                .unwrap();
            {
                let r = mgr.residency_lock.read().await;
                assert!(
                    r.owned_ollama_models.contains(&(origin.clone(), "flip-model:7b".into())),
                    "C11-M06: After ConfirmedExternal -> ConfirmedAbsent -> Equinox load, Equinox MUST claim ownership!"
                );
                assert!(
                    !r.externally_owned_ollama_models.contains(&(origin.clone(), "flip-model:7b".into())),
                    "C11-M06: Obsolete external marker MUST be cleared when Equinox loads an absent model!"
                );
            }

            // Step 3: Owned model vanishes on fast path AND load aborts (HTTP 500) -> stale owned entry MUST be purged!
            chat_fail.store(true, Ordering::SeqCst);
            let abort_res = mgr.chat_scoped(&ol_cfg, &msgs, None, 0.0, 32, true, true).await;
            assert!(abort_res.is_err());
            assert!(
                !mgr.residency_lock.read().await.owned_ollama_models.contains(&(origin.clone(), "flip-model:7b".into())),
                "C11-M06: Aborted load after observing ConfirmedAbsent MUST clear obsolete owned_ollama_models entry!"
            );
            srv.abort();
        }

        // 18. Cycle 13 C12-M04: Remove-then-readd of origin X across skipped IPC revisions
        //     (Rev 1: A owns (X, M) -> Rev 2: B clears X -> Rev 3: X active again with external M)
        //     MUST invalidate Manager A's stale `(X, M)` ownership and send ZERO `keep_alive: 0`!
        {
            let lock_dir = std::env::temp_dir().join(format!("equinox_c13_m04_{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&lock_dir).unwrap();
            let lock_path = lock_dir.join("gpu_residency.lock");

            let ps_has_external = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let keep_alive_zero_hits = Arc::new(AtomicUsize::new(0));
            let ps_ext = ps_has_external.clone();
            let kaz = keep_alive_zero_hits.clone();
            let listener_x = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr_x = listener_x.local_addr().unwrap();
            let origin_x = format!("http://{addr_x}");
            let srv_x = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener_x.accept().await else { break };
                    let ps_ext = ps_ext.clone();
                    let kaz = kaz.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 8192];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        if req.contains("\"keep_alive\":0") || req.contains("\"keep_alive\": 0") {
                            kaz.fetch_add(1, Ordering::SeqCst);
                        }
                        let body = if req.starts_with("GET /api/ps") {
                            if ps_ext.load(Ordering::SeqCst) {
                                r#"{"models":[{"name":"shared-m:7b"}]}"#
                            } else {
                                r#"{"models":[]}"#
                            }
                        } else {
                            r#"{"done":true}"#
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });

            let mut mag_cfg = crate::config::EquinoxConfig::default().local_engine;
            mag_cfg.mode = "external".into();
            mag_cfg.endpoint = "http://127.0.0.1:10100/inference/v1".into();
            mag_cfg.model = "qwen3-coder-30b-a3b".into();

            // Revision 1: Manager A owns (X, shared-m:7b)
            let mgr_a = LocalEngineManager::new_for_test(&mag_cfg, Some(16_384), Some(origin_x.clone()))
                .with_ipc_lock_path(lock_path.clone());
            let ep_a = mgr_a.residency_lock.read().await.ownership_epoch;
            mgr_a
                .record_ollama_load_succeeded(&origin_x, "shared-m:7b", PreloadCheckState::ConfirmedAbsent, ep_a)
                .await
                .unwrap();

            // Revision 2: Manager B verifies X empty and clears X
            let mgr_b = LocalEngineManager::new_for_test(&mag_cfg, Some(16_384), Some(origin_x.clone()))
                .with_ipc_lock_path(lock_path.clone());
            {
                let mut wb = mgr_b.residency_lock.write().await;
                let mut ipc_b = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true).await.unwrap();
                mgr_b
                    .evict_and_reconcile_owned_ollama_with_ipc(&mag_cfg, &mut wb, ipc_b.as_mut())
                    .await
                    .unwrap();
            }

            // Revision 3: External app loads `shared-m:7b` on X, and Manager C marks X active again!
            ps_has_external.store(true, Ordering::SeqCst);
            let mgr_c = LocalEngineManager::new_for_test(&mag_cfg, Some(16_384), Some(origin_x.clone()))
                .with_ipc_lock_path(lock_path.clone());
            {
                let mut wc = mgr_c.residency_lock.write().await;
                let mut ipc_c = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true).await.unwrap();
                if let Some(ref mut lk) = ipc_c {
                    sync_residency_from_authoritative_ipc(&mut wc, lk);
                    wc.unresolved_ollama_origins.insert(origin_x.clone());
                    lk.set_unresolved_ollama_origins(&wc.unresolved_ollama_origins);
                    lk.persist_current_state().unwrap();
                    commit_ipc_sync(&mut wc, lk);
                }
            }

            // Now Manager A observes Revision 3 and attempts to transition to Magnitude!
            // It MUST purge its stale `(X, shared-m:7b)` ownership, classify `shared-m:7b` as external,
            // refuse eviction, and send ZERO `keep_alive: 0` calls!
            {
                let mut wa = mgr_a.residency_lock.write().await;
                let mut ipc_a = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true).await.unwrap();
                let evict_res = mgr_a
                    .evict_and_reconcile_owned_ollama_with_ipc(&mag_cfg, &mut wa, ipc_a.as_mut())
                    .await;
                assert!(
                    evict_res.is_err(),
                    "C12-M04: Manager A MUST block eviction of externally replaced model after remove-then-readd!"
                );
                assert!(
                    !wa.owned_ollama_models.contains(&(origin_x.clone(), "shared-m:7b".into())),
                    "C12-M04: Manager A's obsolete `(X, shared-m:7b)` ownership MUST be purged!"
                );
            }
            assert_eq!(
                keep_alive_zero_hits.load(Ordering::SeqCst),
                0,
                "C12-M04: Manager A MUST NOT send keep_alive=0 to an external model after remove-then-readd!"
            );
            srv_x.abort();
            let _ = std::fs::remove_dir_all(&lock_dir);
        }

        // 19. Cycle 13 C12-M06: Independent primary + fallback ownership reconciliation:
        //     (a) Owned primary vanishes + fails, fallback succeeds -> primary purged AND fallback owned!
        //     (b) Primary succeeds with false-safety refusal, fallback succeeds -> BOTH primary & fallback owned!
        {
            let mode_flag = Arc::new(AtomicUsize::new(0)); // 0=primary 500 + fallback 200, 1=primary refusal + fallback 200
            let mf = mode_flag.clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let origin = format!("http://{addr}");
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    let mf = mf.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 16384];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let resp = if req.starts_with("GET /v1/models") {
                            let body = r#"{"data":[{"id":"heavy-p:14b"},{"id":"qwen3.5:9b"}]}"#;
                            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                        } else if req.starts_with("GET /api/ps") {
                            let body = r#"{"models":[]}"#;
                            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                        } else if req.starts_with("POST /api/chat") {
                            if req.contains("\"heavy-p:14b\"") {
                                if mf.load(Ordering::SeqCst) == 0 {
                                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n".to_string()
                                } else {
                                    let body = r#"{"message":{"role":"assistant","content":"I'm sorry, but I can't complete that request."},"prompt_eval_count":5,"eval_count":10}"#;
                                    format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                                }
                            } else {
                                let body = r#"{"message":{"role":"assistant","content":"fallback ok"},"prompt_eval_count":5,"eval_count":5}"#;
                                format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                            }
                        } else {
                            let body = r#"{"done":true}"#;
                            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                        };
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });

            let mut ol_cfg = crate::config::EquinoxConfig::default().local_engine;
            ol_cfg.mode = "external".into();
            ol_cfg.primary_backend = Some("ollama".into());
            ol_cfg.endpoint = format!("{origin}/v1");
            ol_cfg.model = "heavy-p:14b".into();
            let mgr = LocalEngineManager::new_for_test(&ol_cfg, Some(16_384), Some(origin.clone()))
                .with_ram_available_override_mb(24_000);
            let msgs = vec![json!({"role":"user","content":"edit file"})];
            let tools = vec![json!({"type":"function","function":{"name":"edit_file","parameters":{"type":"object"}}})];

            // Case (a): Seed primary `heavy-p:14b` as previously owned, then post-lock probe observes
            // ConfirmedAbsent, primary fails (500), fallback `qwen3.5:9b` succeeds!
            {
                let mut w = mgr.residency_lock.write().await;
                w.active_lane = ActiveGpuLane::Ollama;
                w.last_known_ollama_origin = Some(origin.clone());
                w.last_reconciled_at = Some(Instant::now());
                w.owned_ollama_models.insert((origin.clone(), "heavy-p:14b".into()));
            }
            let r1 = mgr.chat_scoped(&ol_cfg, &msgs, Some(&tools), 0.0, 32, false, false).await.unwrap();
            assert_eq!(r1.content, "fallback ok");
            {
                let r = mgr.residency_lock.read().await;
                assert!(
                    !r.owned_ollama_models.contains(&(origin.clone(), "heavy-p:14b".into())),
                    "C12-M06(a): Failed vanished primary MUST be purged even when fallback succeeds!"
                );
                assert!(
                    r.owned_ollama_models.contains(&(origin.clone(), "qwen3.5:9b".into())),
                    "C12-M06(a): Successful fallback MUST be recorded as owned!"
                );
            }

            // Case (b): Clear owned set; primary returns false-safety refusal (HTTP 200 -> loaded!),
            // fallback `qwen3.5:9b` also succeeds -> BOTH primary AND fallback MUST be recorded as owned!
            {
                let mut w = mgr.residency_lock.write().await;
                w.owned_ollama_models.clear();
            }
            mode_flag.store(1, Ordering::SeqCst);
            let r2 = mgr.chat_scoped(&ol_cfg, &msgs, Some(&tools), 0.0, 32, false, false).await.unwrap();
            assert_eq!(r2.content, "fallback ok");
            {
                let r = mgr.residency_lock.read().await;
                assert!(
                    r.owned_ollama_models.contains(&(origin.clone(), "heavy-p:14b".into())),
                    "C12-M06(b): Primary that succeeded (false refusal) MUST be recorded as owned even after fallback!"
                );
                assert!(
                    r.owned_ollama_models.contains(&(origin.clone(), "qwen3.5:9b".into())),
                    "C12-M06(b): Successful fallback MUST also be recorded as owned!"
                );
            }
            srv.abort();
        }

        // 20. Cycle 13 C12-M15: Configured LM Studio coder lane (`requested-model` vs `[different-model]`)
        //     MUST report `coder_ready == false` AND reject execution via `chat_for_coder_lane(..., true, ...)`!
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let chat_hits = Arc::new(AtomicUsize::new(0));
            let ch = chat_hits.clone();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    let ch = ch.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let body = if req.starts_with("POST /v1/chat") {
                            ch.fetch_add(1, Ordering::SeqCst);
                            r#"{"choices":[{"message":{"role":"assistant","content":"wrong model"}}]}"#
                        } else {
                            r#"{"data":[{"id":"different-model"}]}"#
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });
            let mut lms_cfg = crate::config::EquinoxConfig::default().local_engine;
            lms_cfg.mode = "external".into();
            lms_cfg.endpoint = format!("http://{addr}/v1");
            lms_cfg.model = "different-model".into();
            lms_cfg.coder_endpoint = Some(format!("http://{addr}/v1"));
            lms_cfg.coder_backend = Some("lm-studio".into());
            lms_cfg.coder_model = Some("requested-model".into());
            let mgr = LocalEngineManager::new_for_test(&lms_cfg, Some(16_384), None)
                .with_ram_available_override_mb(24_000);
            let st = mgr.status_scoped(&lms_cfg, true).await;
            assert!(st.coder_online && !st.coder_model_present && !st.coder_ready);
            let coder_lane = lms_cfg.for_coder_role();
            let msgs = vec![json!({"role":"user","content":"ping"})];
            let err = mgr
                .chat_for_coder_lane(&coder_lane, true, &msgs, None, 0.0, 32)
                .await
                .expect_err("C12-M15: Pinned coder lane MUST refuse to execute `different-model` when `requested-model` is absent!");
            assert!(err.to_string().contains("requested-model"));
            assert_eq!(chat_hits.load(Ordering::SeqCst), 0);
            srv.abort();
        }

        // 21. Cycle 14 C13-M09: Pinned `managed_llama_server` config with a valid `model_path` MUST
        //     attempt managed cold startup instead of returning the generic pinned-offline error!
        {
            let closed_l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let closed_addr = closed_l.local_addr().unwrap();
            drop(closed_l);
            let mut m_cfg = crate::config::EquinoxConfig::default().local_engine;
            m_cfg.mode = "managed_llama_server".into();
            m_cfg.endpoint = format!("http://{closed_addr}/v1");
            m_cfg.model = "managed-qwen4".into();
            m_cfg.model_path = Some("Z:/nonexistent_c13_m09/model.gguf".into());
            m_cfg.llama_server_bin = Some("Z:/nonexistent_c13_m09/llama-server.exe".into());
            let mgr = LocalEngineManager::new_for_test(&m_cfg, Some(16_384), None)
                .with_ram_available_override_mb(24_000);
            let err = mgr
                .ensure_ready_scoped(&m_cfg, false, true)
                .await
                .expect_err("Expected managed cold startup failure for missing test binary");
            assert!(
                !err.to_string().contains("Backend fixado"),
                "C13-M09: Pinned managed_llama_server MUST attempt start_managed_scoped instead of returning generic pinned-offline error! got: {err}"
            );
        }

        // 22. Overwatch R2-WDDM: Persisted Equinox-owned Ollama models survive daemon restarts
        //     so switching to Magnitude cleanly evicts Equinox's own models while STILL blocking
        //     unrecorded third-party external Ollama models!
        {
            let lock_dir = std::env::temp_dir().join(format!("equinox_r2_wddm_{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&lock_dir).unwrap();
            let lock_path = lock_dir.join("gpu_residency.lock");

            let ps_models = Arc::new(tokio::sync::RwLock::new(vec!["granite4:tiny-h".to_string()]));
            let evicted_calls = Arc::new(tokio::sync::RwLock::new(Vec::<String>::new()));
            let ps_c = ps_models.clone();
            let ev_c = evicted_calls.clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let srv = tokio::spawn(async move {
                let app = axum::Router::new()
                    .route(
                        "/api/ps",
                        axum::routing::get({
                            let ps = ps_c.clone();
                            move || {
                                let ps = ps.clone();
                                async move {
                                    let list = ps.read().await.clone();
                                    let arr: Vec<Value> = list.into_iter().map(|n| json!({ "name": n })).collect();
                                    axum::Json(json!({ "models": arr }))
                                }
                            }
                        }),
                    )
                    .route(
                        "/api/generate",
                        axum::routing::post({
                            let ps = ps_c.clone();
                            let ev = ev_c.clone();
                            move |axum::Json(body): axum::Json<Value>| {
                                let ps = ps.clone();
                                let ev = ev.clone();
                                async move {
                                    if body.get("keep_alive").and_then(|v| v.as_i64()) == Some(0) {
                                        if let Some(m) = body.get("model").and_then(|v| v.as_str()) {
                                            ev.write().await.push(m.to_string());
                                            ps.write().await.retain(|x| !x.eq_ignore_ascii_case(m));
                                        }
                                    }
                                    axum::Json(json!({ "done": true }))
                                }
                            }
                        }),
                    );
                axum::serve(listener, app).await.unwrap();
            });

            let mut mag_cfg = crate::config::EquinoxConfig::default().local_engine;
            mag_cfg.mode = "external".into();
            mag_cfg.endpoint = "http://127.0.0.1:10100/inference/v1".into();
            mag_cfg.model = "qwen3.5:9b".into();

            // Daemon instance #1 records Equinox ownership of `granite4:tiny-h`
            let mgr1 = LocalEngineManager::new_for_test(&mag_cfg, Some(16_384), Some(origin.clone()))
                .with_ipc_lock_path(lock_path.clone());
            let ep1 = mgr1.residency_lock.read().await.ownership_epoch;
            mgr1.record_ollama_load_succeeded(&origin, "granite4:tiny-h", PreloadCheckState::ConfirmedAbsent, ep1)
                .await
                .unwrap();

            // Simulated daemon restart: brand-new manager #2 shares only `lock_path` on disk!
            let mgr2 = LocalEngineManager::new_for_test(&mag_cfg, Some(16_384), Some(origin.clone()))
                .with_ipc_lock_path(lock_path.clone());
            {
                let mut w2 = mgr2.residency_lock.write().await;
                let mut ipc2 = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true).await.unwrap();
                let evicted = mgr2
                    .evict_and_reconcile_owned_ollama_with_ipc(&mag_cfg, &mut w2, ipc2.as_mut())
                    .await
                    .expect("R2-WDDM: Restarted daemon MUST evict Equinox's own persisted Ollama model!");
                assert_eq!(evicted, 1);
            }
            assert_eq!(evicted_calls.read().await.clone(), vec!["granite4:tiny-h".to_string()]);

            // Third-party unrecorded model MUST still be blocked fail-closed!
            *ps_models.write().await = vec!["external-user-model:7b".to_string()];
            {
                let mut w2 = mgr2.residency_lock.write().await;
                let mut ipc2 = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true).await.unwrap();
                let err = mgr2
                    .evict_and_reconcile_owned_ollama_with_ipc(&mag_cfg, &mut w2, ipc2.as_mut())
                    .await
                    .expect_err("R2-WDDM: Unrecorded external Ollama model MUST remain protected!");
                assert!(err.to_string().contains("external-user-model:7b"));
            }

            srv.abort();
            let _ = std::fs::remove_dir_all(&lock_dir);
        }
    }

    #[tokio::test]
    async fn is_magnitude_warm_respects_active_lane_and_recency() {
        let cfg = crate::config::EquinoxConfig::default().local_engine;
        let mgr = LocalEngineManager::new(&cfg);
        assert!(!mgr.is_magnitude_warm(1200).await);

        {
            let mut r = mgr.residency_lock.write().await;
            r.active_lane = ActiveGpuLane::Magnitude;
        }
        assert!(!mgr.is_magnitude_warm(1200).await, "must be false without last_used");

        {
            let mut st = mgr.inner.write().await;
            st.last_used = Some(Instant::now());
        }
        assert!(mgr.is_magnitude_warm(1200).await);
        assert!(mgr.should_defer_background_ollama().await);

        {
            let mut st = mgr.inner.write().await;
            st.last_used = Some(Instant::now() - Duration::from_secs(1205));
        }
        assert!(!mgr.is_magnitude_warm(1200).await);
        assert!(mgr.should_defer_background_ollama().await, "6h warm window keeps Magnitude resident past 20m");

        if let Some(expired) =
            Instant::now().checked_sub(Duration::from_secs(LocalEngineManager::MAGNITUDE_WARM_WINDOW_SECS + 5))
        {
            {
                let mut st = mgr.inner.write().await;
                st.last_used = Some(expired);
            }
            assert!(!mgr.should_defer_background_ollama().await);
        }
    }

    #[tokio::test]
    async fn cross_process_magnitude_warm_and_sibling_ollama_ownership_sync() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let lock_dir = std::env::temp_dir().join(format!("equinox_xproc_mag_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&lock_dir).unwrap();
        let lock_path = lock_dir.join("gpu_residency.lock");

        let keep_alive_zero_hits = Arc::new(AtomicUsize::new(0));
        let ollama_resident = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let kaz = keep_alive_zero_hits.clone();
        let ol_res = ollama_resident.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let kaz = kaz.clone();
                let ol_res = ol_res.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let body = if req.starts_with("GET /api/ps") {
                        if ol_res.load(Ordering::SeqCst) {
                            r#"{"models":[{"name":"granite4:tiny-h"}]}"#
                        } else {
                            r#"{"models":[]}"#
                        }
                    } else if req.starts_with("POST /api/generate")
                        && (req.contains("\"keep_alive\":0") || req.contains("\"keep_alive\": 0"))
                    {
                        kaz.fetch_add(1, Ordering::SeqCst);
                        ol_res.store(false, Ordering::SeqCst);
                        r#"{"done":true}"#
                    } else {
                        r#"{"done":true}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let mut mag_cfg = crate::config::EquinoxConfig::default().local_engine;
        mag_cfg.mode = "external".into();
        mag_cfg.endpoint = "http://127.0.0.1:10100/inference/v1".into();
        mag_cfg.model = "qwen4-35b-a3b".into();

        // Part A: Manager A transitions to Magnitude & stamps cross-process warm timestamp.
        let mgr_a = LocalEngineManager::new_for_test(&mag_cfg, Some(16_384), Some(origin.clone()))
            .with_ipc_lock_path(lock_path.clone());
        let mgr_b = LocalEngineManager::new_for_test(&mag_cfg, Some(16_384), Some(origin.clone()))
            .with_ipc_lock_path(lock_path.clone());
        {
            let mut ipc = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                .await
                .unwrap()
                .unwrap();
            let now_unix = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            ipc.set_last_magnitude_used_unix_secs(Some(now_unix));
            ipc.write_state(ActiveGpuLane::Magnitude, None).unwrap();
        }
        // Fresh sibling Manager B (e.g. `equinox mcp`) immediately sees Magnitude warm!
        assert!(
            mgr_b.is_magnitude_warm(600).await,
            "sibling process must detect warm Magnitude via IPC state file"
        );
        assert!(
            !mgr_b.is_magnitude_confirmed_warm_locally("qwen4-35b-a3b", 600).await,
            "local cold-load SLA check must remain conservative across processes/restarts"
        );
        // Verify model mismatch & IPC divergence both invalidate local warm SLA check:
        {
            let mut r = mgr_a.residency_lock.write().await;
            let ipc = CrossProcessGpuLock::acquire(Some(lock_path.clone()), false)
                .await
                .unwrap()
                .unwrap();
            r.active_lane = ActiveGpuLane::Magnitude;
            r.magnitude_confirmed_resident = true;
            r.last_magnitude_model = Some("qwen4-35b-a3b".into());
            r.last_magnitude_confirmed_at = Some(Instant::now());
            commit_ipc_sync(&mut r, &ipc);
        }
        assert!(mgr_a.is_magnitude_confirmed_warm_locally("qwen4-35b-a3b", 600).await);
        assert!(
            !mgr_a.is_magnitude_confirmed_warm_locally("other-model-70b", 600).await,
            "switching requested Magnitude model must return false so cold SLA applies"
        );
        // Codex R25 P2 #7: Restarting or stopping the Magnitude service independently MUST
        // invalidate warm residency so the next work order receives the cold-load Step-1 timeout!
        {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mag_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mag_port = mag_listener.local_addr().unwrap().port();
            let mag_origin = format!("http://127.0.0.1:{mag_port}");
            let mag_ep = format!("{mag_origin}/inference/v1");
            let mag_gen = Arc::new(AtomicU64::new(1));
            let mag_gen_srv = mag_gen.clone();
            let mag_srv = tokio::spawn(async move {
                loop {
                    let Ok((mut s, _)) = mag_listener.accept().await else {
                        break;
                    };
                    let g = mag_gen_srv.load(Ordering::SeqCst);
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        let n = s.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let body = if req.starts_with("GET /inference/v1/models") {
                            r#"{"data":[{"id":"qwen4-35b-a3b"}]}"#.to_string()
                        } else {
                            format!(
                                r#"{{"service":"magnitude-acn","id":"boot-{g}","pid":{},"state":{{"_tag":"Ready"}}}}"#,
                                1000 + g
                            )
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = s.write_all(resp.as_bytes()).await;
                    });
                }
            });
            {
                let mut ipc = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                    .await
                    .unwrap()
                    .unwrap();
                ipc.set_last_magnitude_origin(Some(mag_origin.clone()));
                ipc.persist_current_state().unwrap();
                let mut r = mgr_a.residency_lock.write().await;
                r.last_magnitude_origin = Some(mag_origin.clone());
                r.last_magnitude_instance_id = Some("boot-1:1001".into());
                commit_ipc_sync(&mut r, &ipc);
            }
            assert!(
                mgr_a
                    .is_magnitude_confirmed_warm_for_endpoint(&mag_ep, "qwen4-35b-a3b", 600)
                    .await,
                "same live Magnitude boot instance (boot-1:1001) must remain warm"
            );
            // Codex R44 P2 #7: Probing a DIFFERENT offline Magnitude origin for the same model
            // MUST return false WITHOUT invalidating the active origin's warm residency or IPC!
            {
                let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let closed_port = closed_listener.local_addr().unwrap().port();
                drop(closed_listener);
                let other_ep = format!("http://127.0.0.1:{closed_port}/inference/v1");
                assert!(
                    !mgr_a
                        .is_magnitude_confirmed_warm_for_endpoint(&other_ep, "qwen4-35b-a3b", 600)
                        .await,
                    "Codex R44 P2 #7: different Magnitude origin must return false"
                );
                assert!(
                    mgr_a
                        .is_magnitude_confirmed_warm_for_endpoint(&mag_ep, "qwen4-35b-a3b", 600)
                        .await,
                    "Codex R44 P2 #7: probing a different Magnitude origin MUST NOT invalidate the live active origin!"
                );
            }
            // Independent restart -> new boot id/pid (boot-2:1002)!
            mag_gen.store(2, Ordering::SeqCst);
            assert!(
                !mgr_a
                    .is_magnitude_confirmed_warm_for_endpoint(&mag_ep, "qwen4-35b-a3b", 600)
                    .await,
                "Codex R25 P2 #7: restarted Magnitude service with new id/pid MUST invalidate warm SLA!"
            );
            assert!(
                !mgr_a.residency_lock.read().await.magnitude_confirmed_resident,
                "Codex R25 P2 #7: residency must be cleared after restart mismatch!"
            );
            // Codex R26 P1 #2: Restarted Magnitude with low RAM MUST fail cold-load RAM admission
            // via BOTH `is_model_resident` AND `chat_loopback_only`!
            {
                let mut low_ram_cfg = crate::config::EquinoxConfig::default().local_engine;
                low_ram_cfg.endpoint = mag_ep.clone();
                low_ram_cfg.model = "qwen4-35b-a3b".into();
                low_ram_cfg.mode = "external".into();
                let mgr_low = LocalEngineManager::new_for_test(&low_ram_cfg, Some(16_384), None)
                    .with_ipc_lock_path(lock_path.clone())
                    .with_ram_available_override_mb(1024);
                {
                    let mut ipc = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                        .await
                        .unwrap()
                        .unwrap();
                    let now_unix = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_secs();
                    ipc.set_last_magnitude_used_unix_secs(Some(now_unix));
                    ipc.set_last_magnitude_origin(Some(mag_origin.clone()));
                    ipc.write_state(ActiveGpuLane::Magnitude, None).unwrap();
                    let mut r = mgr_low.residency_lock.write().await;
                    r.active_lane = ActiveGpuLane::Magnitude;
                    r.magnitude_confirmed_resident = true;
                    r.last_magnitude_model = Some("qwen4-35b-a3b".into());
                    r.last_magnitude_origin = Some(mag_origin.clone());
                    r.last_magnitude_confirmed_at = Some(Instant::now());
                    // Stale pre-restart boot identity (live mock now serves boot-2:1002!)
                    r.last_magnitude_instance_id = Some("boot-1:1001".into());
                    commit_ipc_sync(&mut r, &ipc);
                }
                assert!(
                    !mgr_low.is_model_resident(&low_ram_cfg).await,
                    "Codex R26 P1 #2: restarted Magnitude MUST NOT pass is_model_resident!"
                );
                // Re-seed stale boot-1 identity and test direct `chat_loopback_only` RAM gate!
                {
                    let mut ipc = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                        .await
                        .unwrap()
                        .unwrap();
                    let now_unix = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_secs();
                    ipc.set_last_magnitude_used_unix_secs(Some(now_unix));
                    ipc.set_last_magnitude_origin(Some(mag_origin.clone()));
                    ipc.write_state(ActiveGpuLane::Magnitude, None).unwrap();
                    let mut r = mgr_low.residency_lock.write().await;
                    r.active_lane = ActiveGpuLane::Magnitude;
                    r.magnitude_confirmed_resident = true;
                    r.last_magnitude_model = Some("qwen4-35b-a3b".into());
                    r.last_magnitude_origin = Some(mag_origin.clone());
                    r.last_magnitude_confirmed_at = Some(Instant::now());
                    r.last_magnitude_instance_id = Some("boot-1:1001".into());
                    commit_ipc_sync(&mut r, &ipc);
                }
                let msgs = vec![json!({"role":"user","content":"hi"})];
                let err_ram = mgr_low
                    .chat_loopback_only(&low_ram_cfg, &msgs, None, 0.1, 16)
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(
                    err_ram.contains("Proteção anti-crash"),
                    "Codex R26 P1 #2: restarted Magnitude under low RAM MUST be rejected by RAM admission, got: {err_ram}"
                );
            }
            // Codex R26 P2 #3 & #4:
            // - Concurrent eviction during `/health` probe MUST fail post-probe revalidation!
            // - Bounded invalidation MUST NOT block indefinitely when another handle holds IPC lock!
            {
                let delay_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let delay_port = delay_listener.local_addr().unwrap().port();
                let delay_origin = format!("http://127.0.0.1:{delay_port}");
                let delay_ep = format!("{delay_origin}/inference/v1");
                let delay_srv = tokio::spawn(async move {
                    if let Ok((mut s, _)) = delay_listener.accept().await {
                        let mut buf = [0u8; 1024];
                        let _ = s.read(&mut buf).await;
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        let body = r#"{"service":"magnitude-acn","id":"boot-2","pid":1002,"state":{"_tag":"Ready"}}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = s.write_all(resp.as_bytes()).await;
                    }
                });
                {
                    let mut ipc = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                        .await
                        .unwrap()
                        .unwrap();
                    let now_unix = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_secs();
                    ipc.set_last_magnitude_used_unix_secs(Some(now_unix));
                    ipc.set_last_magnitude_origin(Some(delay_origin.clone()));
                    ipc.write_state(ActiveGpuLane::Magnitude, None).unwrap();
                    let mut r = mgr_a.residency_lock.write().await;
                    r.active_lane = ActiveGpuLane::Magnitude;
                    r.magnitude_confirmed_resident = true;
                    r.last_magnitude_model = Some("qwen4-35b-a3b".into());
                    r.last_magnitude_origin = Some(delay_origin.clone());
                    r.last_magnitude_confirmed_at = Some(Instant::now());
                    r.last_magnitude_instance_id = Some("boot-2:1002".into());
                    commit_ipc_sync(&mut r, &ipc);
                }
                let mgr_probe = mgr_a.clone();
                let ep_probe = delay_ep.clone();
                let probe_task = tokio::spawn(async move {
                    mgr_probe
                        .is_magnitude_confirmed_warm_for_endpoint(&ep_probe, "qwen4-35b-a3b", 600)
                        .await
                });
                tokio::time::sleep(Duration::from_millis(30)).await;
                // Concurrent cross-process eviction while `/health` is in flight on SAME daemon boot-2!
                {
                    let mut ipc = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                        .await
                        .unwrap()
                        .unwrap();
                    ipc.write_state(ActiveGpuLane::Ollama, None).unwrap();
                }
                assert!(
                    !probe_task.await.unwrap(),
                    "Codex R26 P2 #3: concurrent eviction during /health probe MUST fail post-probe warm revalidation!"
                );
                delay_srv.abort();

                // P2 #4: Hold exclusive IPC lock -> bounded invalidation MUST return well within 500ms!
                let _held_ipc = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                    .await
                    .unwrap()
                    .unwrap();
                {
                    let mut r = mgr_a.residency_lock.write().await;
                    r.active_lane = ActiveGpuLane::Magnitude;
                    r.magnitude_confirmed_resident = true;
                    r.last_magnitude_instance_id = Some("boot-2:1002".into());
                }
                let t_inv = Instant::now();
                mgr_a
                    .invalidate_magnitude_residency_bounded(None, Duration::from_millis(120))
                    .await;
                assert!(
                    t_inv.elapsed() < Duration::from_secs(1),
                    "Codex R26 P2 #4: bounded invalidation must not block on held IPC lock (took {:?})",
                    t_inv.elapsed()
                );
                assert!(
                    !mgr_a.residency_lock.read().await.magnitude_confirmed_resident,
                    "in-memory residency must still be cleared immediately even when IPC lock is busy"
                );
                drop(_held_ipc);

                // Codex R27 P2 #5: Holding `residency_lock.write()` MUST NOT hang warm-residency probes!
                let _held_res = mgr_a.residency_lock.write().await;
                let t_probe = Instant::now();
                assert!(
                    !mgr_a
                        .is_magnitude_confirmed_warm_for_endpoint(&mag_ep, "qwen4-35b-a3b", 600)
                        .await,
                    "Codex R27 P2 #5: warm probe must return conservative false on lock timeout"
                );
                assert!(
                    t_probe.elapsed() < Duration::from_secs(6),
                    "Codex R27 P2 #5: warm probe must stay bounded under residency_lock contention (took {:?})",
                    t_probe.elapsed()
                );
                drop(_held_res);

                // Codex R27 P1 #1: Magnitude daemon restarting BETWEEN chat_once completion and
                // post-turn /health probe MUST NOT publish warm residency for the new cold boot!
                {
                    let restart_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let restart_port = restart_listener.local_addr().unwrap().port();
                    let restart_ep = format!("http://127.0.0.1:{restart_port}/inference/v1");
                    let boot_id = Arc::new(AtomicU64::new(1));
                    let boot_srv_id = boot_id.clone();
                    let restart_srv = tokio::spawn(async move {
                        loop {
                            let Ok((mut s, _)) = restart_listener.accept().await else { break };
                            let bid = boot_srv_id.clone();
                            tokio::spawn(async move {
                                let mut buf = [0u8; 4096];
                                let n = s.read(&mut buf).await.unwrap_or(0);
                                let req = String::from_utf8_lossy(&buf[..n]);
                                let body = if req.starts_with("GET /inference/v1/models") {
                                    r#"{"data":[{"id":"qwen4-35b-a3b"}]}"#.to_string()
                                } else if req.starts_with("POST ") {
                                    // Simulate independent daemon restart right as inference finishes!
                                    bid.store(2, Ordering::SeqCst);
                                    r#"{"choices":[{"message":{"role":"assistant","content":"ok"}}],"usage":{"prompt_tokens":4,"completion_tokens":4}}"#.to_string()
                                } else {
                                    let g = bid.load(Ordering::SeqCst);
                                    format!(
                                        r#"{{"service":"magnitude-acn","id":"mid-restart-{g}","pid":{},"state":{{"_tag":"Ready"}}}}"#,
                                        2000 + g
                                    )
                                };
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    body.len(),
                                    body
                                );
                                let _ = s.write_all(resp.as_bytes()).await;
                            });
                        }
                    });
                    let mut rcfg = crate::config::EquinoxConfig::default().local_engine;
                    rcfg.endpoint = restart_ep.clone();
                    rcfg.model = "qwen4-35b-a3b".into();
                    rcfg.mode = "external".into();
                    let mgr_rst = LocalEngineManager::new_for_test(&rcfg, Some(16_384), None)
                        .with_ipc_lock_path(lock_path.clone())
                        .with_ram_available_override_mb(24_000);
                    // Seed warm IPC timestamp before mid-turn restart to test R28 P2 #5 clearing!
                    {
                        let mut ipc = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                            .await
                            .unwrap()
                            .unwrap();
                        let now_unix = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap()
                            .as_secs();
                        ipc.set_last_magnitude_used_unix_secs(Some(now_unix));
                        ipc.write_state(ActiveGpuLane::Magnitude, None).unwrap();
                        let mut r = mgr_rst.residency_lock.write().await;
                        r.active_lane = ActiveGpuLane::Magnitude;
                        r.magnitude_confirmed_resident = true;
                        r.last_magnitude_model = Some("qwen4-35b-a3b".into());
                        r.last_magnitude_confirmed_at = Some(Instant::now());
                        r.last_magnitude_instance_id = Some("mid-restart-1:2001".into());
                        commit_ipc_sync(&mut r, &ipc);
                    }
                    let msgs = vec![json!({"role":"user","content":"hi"})];
                    mgr_rst
                        .chat_loopback_only(&rcfg, &msgs, None, 0.1, 16)
                        .await
                        .expect("turn itself succeeds on boot-1");
                    assert!(
                        !mgr_rst.residency_lock.read().await.magnitude_confirmed_resident,
                        "Codex R27 P1 #1: mid-turn restart (boot-1 -> boot-2) MUST NOT confirm warm residency for cold boot-2!"
                    );
                    assert!(
                        !mgr_b.is_magnitude_warm(600).await,
                        "Codex R28 P2 #5: mid-turn restart MUST also clear previous IPC warm timestamp for sibling processes!"
                    );
                    restart_srv.abort();
                }

                // Codex R29 P1 #1/#2/#3 regressions:
                // 1) Failed Magnitude stop MUST block transition to Ollama/Other/ManagedLlama fail-closed!
                {
                    let mgr_stop_fail = LocalEngineManager::new_for_test(&mag_cfg, Some(16_384), Some(origin.clone()))
                        .with_ipc_lock_path(lock_path.clone())
                        .with_test_magnitude_stop_override(false);
                    {
                        let mut ipc = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                            .await
                            .unwrap()
                            .unwrap();
                        ipc.write_state(ActiveGpuLane::Magnitude, None).unwrap();
                        let mut r = mgr_stop_fail.residency_lock.write().await;
                        r.active_lane = ActiveGpuLane::Magnitude;
                        r.magnitude_confirmed_resident = true;
                        commit_ipc_sync(&mut r, &ipc);
                    }
                    let err_stop = mgr_stop_fail
                        .acquire_gpu_residency_guard(&mag_cfg, &format!("{origin}/v1"), ActiveGpuLane::Ollama, "qwen3.5:9b")
                        .await;
                    assert!(
                        err_stop.is_err(),
                        "Codex R29 P1 #1: failed Magnitude eviction MUST reject transition fail-closed!"
                    );
                    // Codex R30 P1 #1: After failed eviction, IPC lane MUST REMAIN `Magnitude`
                    // (NOT `None`!) so a fresh sibling manager ALSO attempts & enforces eviction!
                    let ipc_after_fail = CrossProcessGpuLock::acquire(Some(lock_path.clone()), false)
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(
                        ipc_after_fail.observed_lane,
                        ActiveGpuLane::Magnitude,
                        "Codex R30 P1 #1: failed Magnitude eviction MUST retain IPC lane=Magnitude so sibling managers cannot skip eviction!"
                    );
                    drop(ipc_after_fail);
                }
                // 2) Switching Magnitude model A -> B (BOTH same-manager AND fresh cross-process sibling!)
                //    MUST clear A's confirmation + IPC warm timestamp BEFORE chat_once!
                {
                    let mgr_sw = LocalEngineManager::new_for_test(&mag_cfg, Some(16_384), None)
                        .with_ipc_lock_path(lock_path.clone());
                    {
                        let mut ipc = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                            .await
                            .unwrap()
                            .unwrap();
                        let now_unix = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap()
                            .as_secs();
                        ipc.set_last_magnitude_used_unix_secs(Some(now_unix));
                        ipc.set_last_magnitude_model(Some("model-a".into()));
                        ipc.write_state(ActiveGpuLane::Magnitude, None).unwrap();
                        let mut r = mgr_sw.residency_lock.write().await;
                        r.active_lane = ActiveGpuLane::Magnitude;
                        r.magnitude_confirmed_resident = true;
                        r.last_magnitude_model = Some("model-a".into());
                        r.last_magnitude_confirmed_at = Some(Instant::now());
                        r.last_magnitude_instance_id = Some("boot-2:1002".into());
                        r.last_reconciled_at = Some(Instant::now());
                        commit_ipc_sync(&mut r, &ipc);
                    }
                    // Codex R30 P2 #9: Fresh sibling manager B (with local last_magnitude_model=None)
                    // requesting `model-b` MUST detect cross-process model switch & clear warm timestamp!
                    let mgr_sib_sw = LocalEngineManager::new_for_test(&mag_cfg, Some(16_384), None)
                        .with_ipc_lock_path(lock_path.clone());
                    let (g_sb, ipc_sb, _, _) = mgr_sib_sw
                        .acquire_gpu_residency_guard(&mag_cfg, &mag_ep, ActiveGpuLane::Magnitude, "model-b")
                        .await
                        .unwrap();
                    drop(ipc_sb);
                    drop(g_sb);
                    assert!(
                        !mgr_b.is_magnitude_warm(600).await,
                        "Codex R30 P2 #9: fresh sibling switching Magnitude model A -> B MUST clear IPC warm timestamp!"
                    );
                }
                // 3) Aborted Ollama load (`reconcile_ollama_post_lock_observation(ConfirmedAbsent)`) MUST persist
                //    removed ownership to IPC so a fresh sibling manager does NOT adopt stale ownership!
                {
                    let mgr_o1 = LocalEngineManager::new_for_test(&mag_cfg, Some(16_384), Some(origin.clone()))
                        .with_ipc_lock_path(lock_path.clone());
                    let ep1 = mgr_o1.residency_lock.read().await.ownership_epoch;
                    mgr_o1
                        .record_ollama_load_succeeded(&origin, "aborted-m", PreloadCheckState::ConfirmedAbsent, ep1)
                        .await
                        .unwrap();
                    let ep2 = mgr_o1.residency_lock.read().await.ownership_epoch;
                    mgr_o1
                        .reconcile_ollama_post_lock_observation(
                            &origin,
                            "aborted-m",
                            PreloadCheckState::AlreadyOwned,
                            PreloadCheckState::ConfirmedAbsent,
                            ep2,
                        )
                        .await
                        .unwrap();
                    let ipc_check = CrossProcessGpuLock::acquire(Some(lock_path.clone()), false)
                        .await
                        .unwrap()
                        .unwrap();
                    assert!(
                        !ipc_check
                            .observed_owned_ollama_models
                            .iter()
                            .any(|(_, m)| m == "aborted-m"),
                        "Codex R29 P1 #3: reconcile_ollama_post_lock_observation MUST persist removed ownership to IPC: {:?}",
                        ipc_check.observed_owned_ollama_models
                    );
                }

                // Codex R27 P1 #2: Failed transition to ActiveGpuLane::Other (external Ollama model
                // blocks reconciliation after Magnitude stop) MUST STILL invalidate Magnitude residency!
                {
                    let mut other_cfg = crate::config::EquinoxConfig::default().local_engine;
                    other_cfg.endpoint = format!("{origin}/v1");
                    other_cfg.model = "some-other-model".into();
                    other_cfg.mode = "external".into();
                    let mgr_tr = LocalEngineManager::new_for_test(&mag_cfg, Some(16_384), Some(origin.clone()))
                        .with_ipc_lock_path(lock_path.clone())
                        .with_ram_available_override_mb(24_000);
                    {
                        let mut ipc = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                            .await
                            .unwrap()
                            .unwrap();
                        let now_unix = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap()
                            .as_secs();
                        ipc.set_last_magnitude_used_unix_secs(Some(now_unix));
                        ipc.write_state(ActiveGpuLane::Magnitude, None).unwrap();
                        let mut r = mgr_tr.residency_lock.write().await;
                        r.active_lane = ActiveGpuLane::Magnitude;
                        r.magnitude_confirmed_resident = true;
                        r.last_magnitude_model = Some("qwen4-35b-a3b".into());
                        r.last_magnitude_confirmed_at = Some(Instant::now());
                        r.last_magnitude_instance_id = Some("boot-2:1002".into());
                        commit_ipc_sync(&mut r, &ipc);
                    }
                    // Simulate externally owned Ollama model blocking transition to `Other`!
                    ollama_resident.store(true, Ordering::SeqCst);
                    let err_tr = mgr_tr
                        .acquire_gpu_residency_guard(
                            &other_cfg,
                            "http://127.0.0.1:18080/v1",
                            ActiveGpuLane::Other,
                            "other-m",
                        )
                        .await;
                    assert!(err_tr.is_err(), "external Ollama model must block transition to Other");
                    assert!(
                        !mgr_tr.residency_lock.read().await.magnitude_confirmed_resident,
                        "Codex R27 P1 #2: failed transition after stopping Magnitude MUST clear confirmed residency!"
                    );
                    assert!(
                        !mgr_tr.is_magnitude_warm(600).await,
                        "Codex R27 P1 #2: failed transition after stopping Magnitude MUST clear IPC warm timestamp!"
                    );
                    ollama_resident.store(false, Ordering::SeqCst);
                }
            }
            // Re-confirm on boot-2:1002, then stop service completely -> ConfirmedOffline invalidates!
            mag_srv.abort();
            {
                let mut ipc = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                    .await
                    .unwrap()
                    .unwrap();
                let now_unix = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs();
                ipc.set_last_magnitude_used_unix_secs(Some(now_unix));
                ipc.set_last_magnitude_origin(Some(mag_origin.clone()));
                ipc.write_state(ActiveGpuLane::Magnitude, None).unwrap();
                let mut r = mgr_a.residency_lock.write().await;
                r.active_lane = ActiveGpuLane::Magnitude;
                r.magnitude_confirmed_resident = true;
                r.last_magnitude_model = Some("qwen4-35b-a3b".into());
                r.last_magnitude_origin = Some(mag_origin.clone());
                r.last_magnitude_confirmed_at = Some(Instant::now());
                r.last_magnitude_instance_id = Some("boot-2:1002".into());
                commit_ipc_sync(&mut r, &ipc);
            }
            assert!(
                !mgr_a
                    .is_magnitude_confirmed_warm_for_endpoint(&mag_ep, "qwen4-35b-a3b", 600)
                    .await,
                "Codex R25 P2 #7: stopped Magnitude service MUST invalidate warm SLA!"
            );
            assert!(
                !mgr_a.residency_lock.read().await.magnitude_confirmed_resident,
                "Codex R25 P2 #7: residency must be cleared on ConfirmedOffline!"
            );
            // Restore IPC & mgr_a state for Part B below!
            {
                let mut ipc = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                    .await
                    .unwrap()
                    .unwrap();
                let now_unix = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs();
                ipc.set_last_magnitude_used_unix_secs(Some(now_unix));
                ipc.write_state(ActiveGpuLane::Magnitude, None).unwrap();
                let mut r = mgr_a.residency_lock.write().await;
                r.active_lane = ActiveGpuLane::Magnitude;
                r.magnitude_confirmed_resident = true;
                r.last_magnitude_model = Some("qwen4-35b-a3b".into());
                r.last_magnitude_confirmed_at = Some(Instant::now());
                commit_ipc_sync(&mut r, &ipc);
            }
        }

        // Part B: Transitioning away from Magnitude to Ollama clears warm timestamp across ALL
        // managers (including Manager A, whose in-memory `active_lane` and `last_used` are still
        // locally stamped with recent Magnitude usage!) AND records sibling ownership of `granite4:tiny-h`.
        {
            let mut st_a = mgr_a.inner.write().await;
            st_a.last_used = Some(Instant::now());
        }
        assert!(
            mgr_a.is_magnitude_warm(LocalEngineManager::MAGNITUDE_WARM_WINDOW_SECS).await,
            "Manager A must report Magnitude warm while IPC lane is Magnitude"
        );
        {
            let mut ipc = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                .await
                .unwrap()
                .unwrap();
            ipc.write_state(ActiveGpuLane::Ollama, None).unwrap();
        }
        assert!(
            !mgr_b.is_magnitude_warm(600).await,
            "transitioning to Ollama must clear cross-process Magnitude warm state on sibling"
        );
        assert!(
            !mgr_a.is_magnitude_warm(LocalEngineManager::MAGNITUDE_WARM_WINDOW_SECS).await,
            "Codex R5 P2 #5: Manager A with stale local Magnitude last_used MUST immediately consult IPC and clear warm state when a sibling switches to Ollama!"
        );
        // Codex R6 P2: An unrelated in-flight request (e.g. remote HTTPS inference) on Manager A
        // MUST NOT spoof Magnitude warmth when IPC has transitioned to Ollama; ONLY active local
        // `magnitude_in_flight` holds local warmth!
        {
            mgr_a.in_flight.fetch_add(1, Ordering::SeqCst);
            let _unrelated_req = InFlightGuard(mgr_a.in_flight.clone());
            assert!(
                !mgr_a.is_magnitude_warm(LocalEngineManager::MAGNITUDE_WARM_WINDOW_SECS).await,
                "unrelated in-flight request on Manager A must NOT preserve stale Magnitude warmth after sibling switches to Ollama!"
            );
            mgr_a.magnitude_in_flight.fetch_add(1, Ordering::SeqCst);
            let _active_mag_req = InFlightGuard(mgr_a.magnitude_in_flight.clone());
            assert!(
                mgr_a.is_magnitude_warm(LocalEngineManager::MAGNITUDE_WARM_WINDOW_SECS).await,
                "active local Magnitude inference turn must report Magnitude warm"
            );
        }

        // Simulate Manager A previously knowing origin at gen=1, then sibling Manager B loading
        // `granite4:tiny-h` at gen=2 -> Manager A MUST adopt sibling ownership and evict cleanly!
        {
            let mut wa = mgr_a.residency_lock.write().await;
            let mut ipc_a = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true).await.unwrap();
            mgr_a
                .evict_and_reconcile_owned_ollama_with_ipc(&mag_cfg, &mut wa, ipc_a.as_mut())
                .await
                .unwrap();
        }
        ollama_resident.store(true, Ordering::SeqCst);
        let ep_b = mgr_b.residency_lock.read().await.ownership_epoch;
        mgr_b
            .record_ollama_load_succeeded(&origin, "granite4:tiny-h", PreloadCheckState::ConfirmedAbsent, ep_b)
            .await
            .unwrap();
        {
            let mut wa = mgr_a.residency_lock.write().await;
            let mut ipc_a = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true).await.unwrap();
            let evicted = mgr_a
                .evict_and_reconcile_owned_ollama_with_ipc(&mag_cfg, &mut wa, ipc_a.as_mut())
                .await
                .expect("Manager A must adopt sibling Equinox process ownership of granite4:tiny-h instead of false WDDM external block!");
            assert_eq!(evicted, 1);
        }
        assert_eq!(keep_alive_zero_hits.load(Ordering::SeqCst), 1);

        // Part C (Codex R2 P1 #5): Authoritative model-level ownership removal at unchanged origin
        // generation MUST prune the removed model from sibling Manager A's local ownership!
        {
            let mut wb = mgr_b.residency_lock.write().await;
            let mut ipc_b = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                .await
                .unwrap()
                .unwrap();
            sync_residency_from_authoritative_ipc(&mut wb, &ipc_b);
            wb.unresolved_ollama_origins.insert(origin.clone());
            wb.owned_ollama_models.insert((origin.clone(), "model-a:7b".into()));
            wb.owned_ollama_models.insert((origin.clone(), "model-b:7b".into()));
            ipc_b.set_unresolved_ollama_origins(&wb.unresolved_ollama_origins);
            ipc_b.set_owned_ollama_models(&wb.owned_ollama_models);
            ipc_b.persist_current_state().unwrap();
            commit_ipc_sync(&mut wb, &ipc_b);
        }
        {
            let mut wa = mgr_a.residency_lock.write().await;
            let ipc_a = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                .await
                .unwrap()
                .unwrap();
            sync_residency_from_authoritative_ipc(&mut wa, &ipc_a);
            assert!(wa.owned_ollama_models.contains(&(origin.clone(), "model-a:7b".into())));
            assert!(wa.owned_ollama_models.contains(&(origin.clone(), "model-b:7b".into())));
        }
        // Manager B drops `model-a:7b` while keeping `origin` active at the SAME generation!
        {
            let mut wb = mgr_b.residency_lock.write().await;
            let mut ipc_b = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                .await
                .unwrap()
                .unwrap();
            sync_residency_from_authoritative_ipc(&mut wb, &ipc_b);
            wb.owned_ollama_models.remove(&(origin.clone(), "model-a:7b".into()));
            ipc_b.set_owned_ollama_models(&wb.owned_ollama_models);
            ipc_b.persist_current_state().unwrap();
            commit_ipc_sync(&mut wb, &ipc_b);
        }
        {
            let mut wa = mgr_a.residency_lock.write().await;
            let ipc_a = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                .await
                .unwrap()
                .unwrap();
            sync_residency_from_authoritative_ipc(&mut wa, &ipc_a);
            assert!(
                !wa.owned_ollama_models.contains(&(origin.clone(), "model-a:7b".into())),
                "model-level removal by sibling MUST prune obsolete local ownership even at same origin generation"
            );
            assert!(wa.owned_ollama_models.contains(&(origin.clone(), "model-b:7b".into())));
        }

        // Part D (Codex P1 C12-M04 regression): Ensure Manager B's ownership IS genuinely persisted
        // on disk, then shut down mock Ollama so Manager A's eviction fails closed mid-eviction,
        // and independently read the JSON state file from disk to prove persisted ownership was
        // atomically cleared BEFORE the failed eviction!
        ollama_resident.store(true, Ordering::SeqCst);
        let ep_b2 = {
            let mut wb = mgr_b.residency_lock.write().await;
            let ipc_b = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                .await
                .unwrap()
                .unwrap();
            sync_residency_from_authoritative_ipc(&mut wb, &ipc_b);
            wb.ownership_epoch
        };
        mgr_b
            .record_ollama_load_succeeded(&origin, "granite4:tiny-h", PreloadCheckState::ConfirmedAbsent, ep_b2)
            .await
            .unwrap();
        let state_file = CrossProcessGpuLock::state_path_for(&lock_path);
        let pre_fail_disk: GpuIpcStateRecord =
            serde_json::from_str(&std::fs::read_to_string(&state_file).unwrap()).unwrap();
        assert!(
            pre_fail_disk
                .owned_ollama_models
                .iter()
                .any(|(o, m)| o == &origin && m == "granite4:tiny-h"),
            "setup must confirm granite4:tiny-h ownership is persisted on disk before testing failed eviction"
        );
        // Shut down the mock Ollama server so eviction fails closed mid-eviction!
        srv.abort();
        tokio::time::sleep(Duration::from_millis(50)).await;
        {
            let mut wa = mgr_a.residency_lock.write().await;
            let mut ipc_a = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true).await.unwrap();
            let res = mgr_a
                .evict_and_reconcile_owned_ollama_with_ipc(&mag_cfg, &mut wa, ipc_a.as_mut())
                .await;
            assert!(res.is_err(), "offline previously active origin must fail closed");
        }
        // Independently reopen state file from disk (not in-memory lock field) to prove durable clearing!
        let post_fail_disk: GpuIpcStateRecord =
            serde_json::from_str(&std::fs::read_to_string(&state_file).unwrap()).unwrap();
        assert!(
            post_fail_disk.owned_ollama_models.is_empty(),
            "persisted owned_ollama_models on disk MUST be atomically cleared BEFORE eviction attempt!"
        );

        // Part E (Codex R3/R4 P1 #6 rollback high-water mark regression):
        // Sequence: rev=N (synced) -> rev=N-2 (rollback) -> rev=N-1 (still below high-water mark N!).
        // NEITHER N-2 NOR N-1 may re-import historical `owned_ollama_models`!
        let high_rev = post_fail_disk.state_revision.max(3);
        let rolled_back_low = GpuIpcStateRecord {
            version: 2,
            lane: "ollama".into(),
            managed_pid: None,
            startup_pending_owner_pid: None,
            startup_pending_bin_name: None,
            unresolved_ollama_origins: vec![origin.clone()],
            state_revision: high_rev.saturating_sub(2),
            ollama_origin_generations: post_fail_disk.ollama_origin_generations.clone(),
            owned_ollama_models: vec![(origin.clone(), "rolled-back-ghost-1:7b".into())],
            state_nonce: Some("older-restored-snapshot-nonce-1".into()),
            state_chain_id: post_fail_disk.state_chain_id.clone(),
            last_magnitude_used_unix_secs: None,
            last_magnitude_origin: None,
            last_magnitude_model: None,
            unresolved_magnitude_origins: vec![],
        };
        std::fs::write(&state_file, serde_json::to_vec(&rolled_back_low).unwrap()).unwrap();
        {
            let mut wa = mgr_a.residency_lock.write().await;
            let ipc_a = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                .await
                .unwrap()
                .unwrap();
            sync_residency_from_authoritative_ipc(&mut wa, &ipc_a);
            assert!(
                wa.owned_ollama_models.is_empty(),
                "decreasing same-chain rollback (N -> N-2) MUST NOT resurrect rolled-back ownership!"
            );
        }
        let rolled_back_mid = GpuIpcStateRecord {
            state_revision: high_rev.saturating_sub(1),
            owned_ollama_models: vec![(origin.clone(), "rolled-back-ghost-2:7b".into())],
            state_nonce: Some("older-restored-snapshot-nonce-2".into()),
            ..rolled_back_low.clone()
        };
        std::fs::write(&state_file, serde_json::to_vec(&rolled_back_mid).unwrap()).unwrap();
        {
            let mut wa = mgr_a.residency_lock.write().await;
            let ipc_a = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                .await
                .unwrap()
                .unwrap();
            sync_residency_from_authoritative_ipc(&mut wa, &ipc_a);
            assert!(
                wa.owned_ollama_models.is_empty(),
                "re-ascending below high-water mark (N -> N-2 -> N-1) MUST STILL refuse historical ownership!"
            );
        }

        // Part F (Codex R5 P1 #2 four-state regression):
        // Chain A rev=N (observed) -> state file disappears -> restored Chain A rev=N-2 -> Chain A rev=N-1.
        // Per-chain high-water mark MUST survive state-file disappearance so rev=N-1 STILL cannot resurrect ownership!
        let _ = std::fs::remove_file(&state_file);
        {
            let mut wa = mgr_a.residency_lock.write().await;
            let ipc_a = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                .await
                .unwrap()
                .unwrap();
            assert!(!ipc_a.observed_has_state_file);
            sync_residency_from_authoritative_ipc(&mut wa, &ipc_a);
            assert!(wa.owned_ollama_models.is_empty());
            assert!(wa.ipc_state_lost);
        }
        // State 3: Restore Chain A at rev = N-2
        std::fs::write(&state_file, serde_json::to_vec(&rolled_back_low).unwrap()).unwrap();
        {
            let mut wa = mgr_a.residency_lock.write().await;
            let ipc_a = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                .await
                .unwrap()
                .unwrap();
            sync_residency_from_authoritative_ipc(&mut wa, &ipc_a);
            assert!(
                wa.owned_ollama_models.is_empty(),
                "restoring older Chain A snapshot after missing file MUST remain blocked"
            );
        }
        // State 4: Advance restored Chain A to rev = N-1 (still <= original Chain A high-water mark N!)
        std::fs::write(&state_file, serde_json::to_vec(&rolled_back_mid).unwrap()).unwrap();
        {
            let mut wa = mgr_a.residency_lock.write().await;
            let ipc_a = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                .await
                .unwrap()
                .unwrap();
            sync_residency_from_authoritative_ipc(&mut wa, &ipc_a);
            assert!(
                wa.owned_ollama_models.is_empty(),
                "Codex R5 P1 #2: advancing restored Chain A below its pre-disappearance high-water mark (N -> missing -> N-2 -> N-1) MUST STILL refuse historical ownership!"
            );
        }

        let _ = std::fs::remove_dir_all(&lock_dir);
    }

    async fn spawn_empty_ollama_mock() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    let body = r#"{"models":[]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        format!("http://127.0.0.1:{}", addr.port())
    }

    #[tokio::test]
    async fn codex_r31_magnitude_origin_switch_and_unknown_model_fast_path_rejected() {
        let mock_ol = spawn_empty_ollama_mock().await;
        let lock_dir = std::env::temp_dir().join(format!(
            "equinox_r31_mag_{}",
            uuid::Uuid::new_v4().simple()
        ));
        let _ = std::fs::create_dir_all(&lock_dir);
        let lock_path = lock_dir.join("gpu.lock");
        let state_file = CrossProcessGpuLock::state_path_for(&lock_path);

        // 1. Codex R31 P1 #3: Switching Magnitude origin (:10101 -> :10100) on <=16GB GPU MUST evict
        // the previous origin BEFORE replacing `last_magnitude_origin`; if eviction fails, IPC MUST
        // preserve `lane = "magnitude"` AND `last_magnitude_origin = "http://127.0.0.1:10101"`!
        let mut cfg_10101 = crate::config::EquinoxConfig::default().local_engine;
        cfg_10101.endpoint = "http://127.0.0.1:10101/inference/v1".into();
        cfg_10101.model = "model-a".into();
        let mgr_a = LocalEngineManager::new_for_test(&cfg_10101, Some(16_384), Some(mock_ol.clone()))
            .with_ipc_lock_path(lock_path.clone())
            .with_ram_available_override_mb(65_536);
        {
            let (_g, _ipc, _, _) = mgr_a
                .acquire_gpu_residency_guard(
                    &cfg_10101,
                    "http://127.0.0.1:10101/inference/v1",
                    ActiveGpuLane::Magnitude,
                    "model-a",
                )
                .await
                .unwrap();
        }
        // Stamp warm model-a in IPC so we also exercise P2 #10 below.
        {
            let mut lk = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                .await
                .unwrap()
                .unwrap();
            lk.set_last_magnitude_used_unix_secs(Some(1_900_000_000));
            lk.set_last_magnitude_model(Some("model-a".into()));
            lk.persist_current_state().unwrap();
        }

        // Sibling manager trying to switch to :10100 while stop fails -> MUST fail closed AND keep :10101!
        let mut cfg_10100 = crate::config::EquinoxConfig::default().local_engine;
        cfg_10100.endpoint = "http://127.0.0.1:10100/inference/v1".into();
        cfg_10100.model = "model-b".into();
        let mgr_b_fail = LocalEngineManager::new_for_test(&cfg_10100, Some(16_384), Some(mock_ol.clone()))
            .with_ipc_lock_path(lock_path.clone())
            .with_ram_available_override_mb(65_536)
            .with_test_magnitude_stop_override(false);
        let switch_err = mgr_b_fail
            .acquire_gpu_residency_guard(
                &cfg_10100,
                "http://127.0.0.1:10100/inference/v1",
                ActiveGpuLane::Magnitude,
                "model-b",
            )
            .await;
        assert!(
            switch_err.is_err(),
            "Codex R31 P1 #3: Magnitude origin switch MUST fail closed when previous origin eviction fails!"
        );
        let rec_after_fail: GpuIpcStateRecord =
            serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        assert_eq!(rec_after_fail.lane, "magnitude");
        assert_eq!(
            rec_after_fail.last_magnitude_origin.as_deref(),
            Some("http://127.0.0.1:10101"),
            "Codex R31 P1 #3: failed origin eviction MUST preserve previous Magnitude origin in IPC!"
        );

        // 2. Codex R31 P2 #10: Fresh sibling manager acquires guard for model-a (local last_magnitude_model == None),
        // then before confirmation a request for model-b arrives -> MUST NOT take fast path; MUST clear IPC warm!
        {
            let mut lk = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                .await
                .unwrap()
                .unwrap();
            lk.set_last_magnitude_used_unix_secs(Some(1_900_000_000));
            lk.set_last_magnitude_model(Some("model-a".into()));
            lk.persist_current_state().unwrap();
        }
        let mgr_sib = LocalEngineManager::new_for_test(&cfg_10101, Some(16_384), Some(mock_ol.clone()))
            .with_ipc_lock_path(lock_path.clone())
            .with_ram_available_override_mb(65_536);
        {
            let (_g_a, _ipc_a, _, _) = mgr_sib
                .acquire_gpu_residency_guard(
                    &cfg_10101,
                    "http://127.0.0.1:10101/inference/v1",
                    ActiveGpuLane::Magnitude,
                    "model-a",
                )
                .await
                .unwrap();
        }
        // Local `last_magnitude_model` is still `None` (no post-turn confirm yet), while IPC holds warm `model-a`.
        {
            let (_g_b, _ipc_b, _, _) = mgr_sib
                .acquire_gpu_residency_guard(
                    &cfg_10101,
                    "http://127.0.0.1:10101/inference/v1",
                    ActiveGpuLane::Magnitude,
                    "model-b",
                )
                .await
                .unwrap();
        }
        let rec_after_b: GpuIpcStateRecord =
            serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        assert_eq!(
            rec_after_b.last_magnitude_used_unix_secs, None,
            "Codex R31 P2 #10: unconfirmed local model MUST NOT take fast path when switching to model-b!"
        );
        assert_eq!(rec_after_b.last_magnitude_model, None);

        // 3. Codex R32 P1 #1: Deleting the IPC state file while manager A still holds a locally
        // known custom Magnitude origin (:10101) MUST NOT forget :10101 when switching to :10100!
        let _ = std::fs::remove_file(&state_file);
        let mgr_loss = LocalEngineManager::new_for_test(&cfg_10101, Some(16_384), Some(mock_ol.clone()))
            .with_ipc_lock_path(lock_path.clone())
            .with_ram_available_override_mb(65_536)
            .with_test_magnitude_stop_override(false);
        {
            let (_g, _ipc, _, _) = mgr_loss
                .acquire_gpu_residency_guard(
                    &cfg_10101,
                    "http://127.0.0.1:10101/inference/v1",
                    ActiveGpuLane::Magnitude,
                    "model-a",
                )
                .await
                .unwrap();
        }
        // Delete the IPC state file while `mgr_loss` stays alive with :10101 resident!
        let _ = std::fs::remove_file(&state_file);
        let switch_after_loss = mgr_loss
            .acquire_gpu_residency_guard(
                &cfg_10100,
                "http://127.0.0.1:10100/inference/v1",
                ActiveGpuLane::Magnitude,
                "model-b",
            )
            .await;
        assert!(
            switch_after_loss.is_err(),
            "Codex R32 P1 #1: IPC file loss MUST preserve custom :10101 origin and force eviction before switching to :10100!"
        );
        let rec_reanchored: GpuIpcStateRecord =
            serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        assert_eq!(rec_reanchored.lane, "magnitude");
        assert_eq!(
            rec_reanchored.last_magnitude_origin.as_deref(),
            Some("http://127.0.0.1:10101"),
            "Codex R32 P1 #1: retained custom origin must be re-anchored in IPC on failed eviction!"
        );

        // 4. Codex R33 P1 #3: Once peer B evicts Magnitude and publishes authoritative Ollama IPC,
        // manager A's stale local `ActiveGpuLane::Magnitude` MUST be cleared on sync so A can
        // transition to Ollama cleanly WITHOUT attempting another spurious Magnitude stop!
        {
            let mut lk = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                .await
                .unwrap()
                .unwrap();
            lk.set_last_magnitude_origin(None);
            lk.set_last_magnitude_model(None);
            lk.set_last_magnitude_used_unix_secs(None);
            lk.set_unresolved_magnitude_origins(&std::collections::BTreeSet::new());
            lk.write_state(ActiveGpuLane::Ollama, None).unwrap();
        }
        let mut cfg_ol = crate::config::EquinoxConfig::default().local_engine;
        cfg_ol.endpoint = format!("{mock_ol}/v1");
        cfg_ol.model = "qwen3.5:9b".into();
        let ol_ok = mgr_loss
            .acquire_gpu_residency_guard(
                &cfg_ol,
                &format!("{mock_ol}/v1"),
                ActiveGpuLane::Ollama,
                "qwen3.5:9b",
            )
            .await;
        assert!(
            ol_ok.is_ok(),
            "Codex R33 P1 #3: authoritative Ollama IPC MUST clear stale local Magnitude lane without spurious stop! err={:?}",
            ol_ok.err()
        );

        let _ = std::fs::remove_dir_all(&lock_dir);
    }

    #[tokio::test]
    async fn codex_r34_ipc_rollback_preserves_magnitude_origin_and_pending_model_bumps_epoch() {
        let mock_ol = spawn_empty_ollama_mock().await;
        let lock_dir = std::env::temp_dir().join(format!(
            "equinox_r34_mag_{}",
            uuid::Uuid::new_v4().simple()
        ));
        let _ = std::fs::create_dir_all(&lock_dir);
        let lock_path = lock_dir.join("gpu.lock");
        let state_file = CrossProcessGpuLock::state_path_for(&lock_path);

        // Part A (Codex R34 P1 #1): Manager A activates Magnitude at custom :10101 (advancing to
        // revision >= 3 on Chain A), then an older same-chain snapshot (`rev = N - 2`, `lane=ollama`)
        // is restored on disk. Manager A MUST NOT clear its retained :10101 origin or let Ollama
        // proceed without evicting :10101, AND MUST re-anchor Magnitude above the high-water mark!
        let mut cfg_10101 = crate::config::EquinoxConfig::default().local_engine;
        cfg_10101.endpoint = "http://127.0.0.1:10101/inference/v1".into();
        cfg_10101.model = "model-a".into();
        let mgr_a = LocalEngineManager::new_for_test(
            &cfg_10101,
            Some(16_384),
            Some(mock_ol.clone()),
        )
        .with_ipc_lock_path(lock_path.clone())
        .with_ram_available_override_mb(65_536)
        .with_test_magnitude_stop_override(false);
        // Advance Chain A across 3 revisions so we can roll back strictly inside the same chain.
        for _ in 0..3 {
            let mut lk = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                .await
                .unwrap()
                .unwrap();
            lk.set_last_magnitude_origin(Some("http://127.0.0.1:10101".into()));
            lk.write_state(ActiveGpuLane::Magnitude, None).unwrap();
        }
        let (epoch_a, rev_a, nonce_a) = {
            let (g_a, _ipc_a, _, ep_a) = mgr_a
                .acquire_gpu_residency_guard(
                    &cfg_10101,
                    "http://127.0.0.1:10101/inference/v1",
                    ActiveGpuLane::Magnitude,
                    "model-a",
                )
                .await
                .unwrap();
            (ep_a, g_a.last_synced_ipc_revision, g_a.last_synced_ipc_nonce.clone())
        };
        let high_rec: GpuIpcStateRecord =
            serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        assert!(high_rec.state_revision >= 3);

        // Restore older same-chain snapshot (`rev = high_rev - 2`, `lane = ollama`, ghost owned model).
        let rolled_back = GpuIpcStateRecord {
            lane: "ollama".into(),
            state_revision: high_rec.state_revision.saturating_sub(2),
            state_nonce: Some("older-chain-a-nonce".into()),
            last_magnitude_origin: None,
            last_magnitude_model: None,
            last_magnitude_used_unix_secs: None,
            unresolved_ollama_origins: vec![mock_ol.clone()],
            owned_ollama_models: vec![(mock_ol.clone(), "ghost:7b".into())],
            ..high_rec.clone()
        };
        std::fs::write(&state_file, serde_json::to_vec(&rolled_back).unwrap()).unwrap();

        let mut cfg_ol = crate::config::EquinoxConfig::default().local_engine;
        cfg_ol.endpoint = format!("{mock_ol}/v1");
        cfg_ol.model = "qwen3.5:9b".into();
        let ol_after_rb = mgr_a
            .acquire_gpu_residency_guard(
                &cfg_ol,
                &format!("{mock_ol}/v1"),
                ActiveGpuLane::Ollama,
                "qwen3.5:9b",
            )
            .await;
        assert!(
            ol_after_rb.is_err(),
            "Codex R34 P1 #1: same-chain IPC rollback to `lane=ollama` MUST NOT skip evicting live :10101 Magnitude!"
        );
        let reanchored: GpuIpcStateRecord =
            serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        assert_eq!(reanchored.lane, "magnitude");
        assert_eq!(
            reanchored.last_magnitude_origin.as_deref(),
            Some("http://127.0.0.1:10101"),
            "Codex R34 P1 #1: retained Magnitude origin must be re-anchored on disk after rollback!"
        );
        assert!(
            reanchored.state_revision > high_rec.state_revision,
            "re-anchored revision ({}) must strictly exceed pre-rollback high-water mark ({})!",
            reanchored.state_revision,
            high_rec.state_revision
        );
        assert!(
            reanchored.owned_ollama_models.is_empty(),
            "rolled-back ghost Ollama ownership must NEVER be re-certified during re-anchor!"
        );

        // Part B (Codex R34 P1 #2): Unconfirmed Request A for `model-a` is followed by Request B
        // for `model-b` while `last_magnitude_model` and IPC warm timestamp are still None ->
        // Request B MUST bump `ownership_epoch`, advance IPC revision/nonce, and update
        // `last_magnitude_pending_model` so Request A's stale `(epoch_a, rev_a, nonce_a)` is rejected!
        let lock_path_b = lock_dir.join("gpu_part_b.lock");
        let mgr_b_ep = LocalEngineManager::new_for_test(
            &cfg_10101,
            Some(16_384),
            Some(mock_ol.clone()),
        )
        .with_ipc_lock_path(lock_path_b)
        .with_ram_available_override_mb(65_536)
        .with_test_magnitude_stop_override(false);
        let (epoch_a2, rev_a2, nonce_a2) = {
            let (g_a2, _ipc_a2, _, ep_a2) = mgr_b_ep
                .acquire_gpu_residency_guard(
                    &cfg_10101,
                    "http://127.0.0.1:10101/inference/v1",
                    ActiveGpuLane::Magnitude,
                    "model-a",
                )
                .await
                .unwrap();
            assert_eq!(g_a2.last_magnitude_model, None);
            assert_eq!(g_a2.last_magnitude_pending_model.as_deref(), Some("model-a"));
            (ep_a2, g_a2.last_synced_ipc_revision, g_a2.last_synced_ipc_nonce.clone())
        };
        let (epoch_b, rev_b, nonce_b) = {
            let (g_b, _ipc_b, _, ep_b) = mgr_b_ep
                .acquire_gpu_residency_guard(
                    &cfg_10101,
                    "http://127.0.0.1:10101/inference/v1",
                    ActiveGpuLane::Magnitude,
                    "model-b",
                )
                .await
                .unwrap();
            assert_eq!(g_b.last_magnitude_pending_model.as_deref(), Some("model-b"));
            (ep_b, g_b.last_synced_ipc_revision, g_b.last_synced_ipc_nonce.clone())
        };
        assert_ne!(
            epoch_b, epoch_a2,
            "Codex R34 P1 #2: switching unconfirmed Magnitude model (A -> B) MUST bump ownership_epoch!"
        );
        assert!(rev_b > rev_a2 && nonce_b != nonce_a2 && (epoch_a != epoch_b || rev_a != rev_b || nonce_a != nonce_b));

        let _ = std::fs::remove_dir_all(&lock_dir);
    }

    #[tokio::test]
    async fn codex_r35_chain_reset_preserves_both_magnitude_origins_and_rollback_retains_ollama() {
        let mock_ol = spawn_empty_ollama_mock().await;
        let lock_dir = std::env::temp_dir().join(format!(
            "equinox_r35_gpu_{}",
            uuid::Uuid::new_v4().simple()
        ));
        let _ = std::fs::create_dir_all(&lock_dir);
        let lock_path = lock_dir.join("gpu.lock");
        let state_file = CrossProcessGpuLock::state_path_for(&lock_path);

        // Part A (Codex R35 P1 #1): Manager A remembers Magnitude at :10101. IPC file disappears,
        // Manager B creates a brand-new chain and activates Magnitude at :10100. Manager A tries
        // to switch to Ollama -> MUST preserve BOTH :10101 AND :10100 in `unresolved_magnitude_origins`
        // (never overwriting :10100 with :10101!) and fail closed until BOTH are evicted!
        let mut cfg_10101 = crate::config::EquinoxConfig::default().local_engine;
        cfg_10101.endpoint = "http://127.0.0.1:10101/inference/v1".into();
        cfg_10101.model = "model-a".into();
        let mgr_a = LocalEngineManager::new_for_test(
            &cfg_10101,
            Some(16_384),
            Some(mock_ol.clone()),
        )
        .with_ipc_lock_path(lock_path.clone())
        .with_ram_available_override_mb(65_536)
        .with_test_magnitude_stop_override(false);
        {
            let (_g, _ipc, _, _) = mgr_a
                .acquire_gpu_residency_guard(
                    &cfg_10101,
                    "http://127.0.0.1:10101/inference/v1",
                    ActiveGpuLane::Magnitude,
                    "model-a",
                )
                .await
                .unwrap();
        }
        // Delete IPC file -> Manager B starts a fresh chain with Magnitude at :10100!
        let _ = std::fs::remove_file(&state_file);
        let mut cfg_10100 = crate::config::EquinoxConfig::default().local_engine;
        cfg_10100.endpoint = "http://127.0.0.1:10100/inference/v1".into();
        cfg_10100.model = "model-b".into();
        let mgr_b = LocalEngineManager::new_for_test(
            &cfg_10100,
            Some(16_384),
            Some(mock_ol.clone()),
        )
        .with_ipc_lock_path(lock_path.clone())
        .with_ram_available_override_mb(65_536);
        {
            let (_g, _ipc, _, _) = mgr_b
                .acquire_gpu_residency_guard(
                    &cfg_10100,
                    "http://127.0.0.1:10100/inference/v1",
                    ActiveGpuLane::Magnitude,
                    "model-b",
                )
                .await
                .unwrap();
        }
        let mut cfg_ol = crate::config::EquinoxConfig::default().local_engine;
        cfg_ol.endpoint = format!("{mock_ol}/v1");
        cfg_ol.model = "qwen3.5:9b".into();
        let res_ol = mgr_a
            .acquire_gpu_residency_guard(
                &cfg_ol,
                &format!("{mock_ol}/v1"),
                ActiveGpuLane::Ollama,
                "qwen3.5:9b",
            )
            .await;
        assert!(res_ol.is_err(), "P1 #1: transition must fail closed while stop is blocked");
        let rec_union: GpuIpcStateRecord =
            serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        assert!(
            rec_union
                .unresolved_magnitude_origins
                .iter()
                .any(|o| o == "http://127.0.0.1:10100")
                && rec_union
                    .unresolved_magnitude_origins
                    .iter()
                    .any(|o| o == "http://127.0.0.1:10101"),
            "Codex R35 P1 #1: re-anchoring after chain_reset MUST preserve BOTH :10100 and :10101! got={:?}",
            rec_union.unresolved_magnitude_origins
        );

        // Part B (Codex R35 P1 #2): Same-chain IPC rollback MUST retain unresolved custom Ollama
        // origin `:11435` (while invalidating owned model cache) and persist the union on disk!
        let _ = std::fs::remove_file(&state_file);
        let mgr_o = LocalEngineManager::new_for_test(
            &cfg_ol,
            Some(16_384),
            Some(mock_ol.clone()),
        )
        .with_ipc_lock_path(lock_path.clone())
        .with_ram_available_override_mb(65_536);
        let mut high_rec_opt = None;
        for _ in 0..3 {
            let mut lk = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                .await
                .unwrap()
                .unwrap();
            let mut set = std::collections::HashSet::new();
            set.insert("http://127.0.0.1:11435".to_string());
            lk.set_unresolved_ollama_origins(&set);
            lk.write_state(ActiveGpuLane::Ollama, None).unwrap();
            let mut w = mgr_o.residency_lock.write().await;
            w.active_lane = ActiveGpuLane::Ollama;
            w.last_known_ollama_origin = Some("http://127.0.0.1:11435".into());
            w.unresolved_ollama_origins = set;
            w.owned_ollama_models
                .insert(("http://127.0.0.1:11435".into(), "qwen:9b".into()));
            commit_ipc_sync(&mut w, &lk);
            high_rec_opt = Some(
                serde_json::from_slice::<GpuIpcStateRecord>(&std::fs::read(&state_file).unwrap())
                    .unwrap(),
            );
        }
        let high_rec = high_rec_opt.unwrap();
        let rolled_back_ollama = GpuIpcStateRecord {
            state_revision: high_rec.state_revision.saturating_sub(2),
            state_nonce: Some("older-ollama-nonce".into()),
            unresolved_ollama_origins: vec![],
            owned_ollama_models: vec![],
            ..high_rec.clone()
        };
        std::fs::write(&state_file, serde_json::to_vec(&rolled_back_ollama).unwrap()).unwrap();
        {
            let mut w = mgr_o.residency_lock.write().await;
            let mut lk = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                .await
                .unwrap()
                .unwrap();
            sync_residency_from_authoritative_ipc(&mut w, &lk);
            assert!(
                w.owned_ollama_models.is_empty(),
                "rollback must still invalidate cached owned_ollama_models"
            );
            assert!(
                w.unresolved_ollama_origins.contains("http://127.0.0.1:11435"),
                "Codex R35 P1 #2: same-chain rollback MUST retain unresolved custom Ollama origin :11435!"
            );
            assert_eq!(
                w.last_known_ollama_origin.as_deref(),
                Some("http://127.0.0.1:11435")
            );
            LocalEngineManager::reanchor_retained_magnitude_origin_if_ipc_lost(
                &mut w,
                Some(&mut lk),
            )
            .unwrap();
        }
        let persisted_after_rb: GpuIpcStateRecord =
            serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        assert!(
            persisted_after_rb
                .unresolved_ollama_origins
                .iter()
                .any(|o| o == "http://127.0.0.1:11435"),
            "Codex R35 P1 #2: re-anchoring must persist retained :11435 to IPC!"
        );
        assert!(persisted_after_rb.state_revision > high_rec.state_revision);

        let _ = std::fs::remove_dir_all(&lock_dir);
    }

    #[tokio::test]
    async fn codex_r36_unchanged_magnitude_ipc_preserves_warm_state_and_ollama_reanchors_on_epoch_mismatch() {
        let mock_ol = spawn_empty_ollama_mock().await;
        let lock_dir = std::env::temp_dir().join(format!(
            "equinox_r36_gpu_{}",
            uuid::Uuid::new_v4().simple()
        ));
        let _ = std::fs::create_dir_all(&lock_dir);
        let lock_path = lock_dir.join("gpu.lock");
        let state_file = CrossProcessGpuLock::state_path_for(&lock_path);

        // Part A (Codex R36 P2 #10): Warm Magnitude state re-entering slow path after 5s fast-path
        // expiry with UNCHANGED IPC identity MUST preserve warm `last_magnitude_model` and
        // `last_magnitude_used_at` AND keep `unresolved_magnitude_origins` empty!
        let mut cfg_mag = crate::config::EquinoxConfig::default().local_engine;
        cfg_mag.endpoint = "http://127.0.0.1:10100/inference/v1".into();
        cfg_mag.model = "qwen4-35b-a3b".into();
        let mgr = LocalEngineManager::new_for_test(
            &cfg_mag,
            Some(16_384),
            Some(mock_ol.clone()),
        )
        .with_ipc_lock_path(lock_path.clone())
        .with_ram_available_override_mb(65_536);
        {
            let (_g, _ipc, _, _) = mgr
                .acquire_gpu_residency_guard(
                    &cfg_mag,
                    "http://127.0.0.1:10100/inference/v1",
                    ActiveGpuLane::Magnitude,
                    "qwen4-35b-a3b",
                )
                .await
                .unwrap();
        }
        // Simulate completed Magnitude turn certifying warm model + timestamp in both memory & IPC.
        let warm_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        {
            let mut w = mgr.residency_lock.write().await;
            let mut lk = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                .await
                .unwrap()
                .unwrap();
            w.last_magnitude_model = Some("qwen4-35b-a3b".into());
            w.last_magnitude_pending_model = None;
            w.magnitude_confirmed_resident = true;
            w.last_magnitude_confirmed_at = Some(std::time::Instant::now());
            // Expire the 5s fast-path window so the next acquire enters the exclusive slow path!
            w.last_reconciled_at = std::time::Instant::now().checked_sub(Duration::from_secs(10));
            lk.set_last_magnitude_model(Some("qwen4-35b-a3b".into()));
            lk.set_last_magnitude_used_unix_secs(Some(warm_unix));
            lk.persist_current_state().unwrap();
            commit_ipc_sync(&mut w, &lk);
        }
        {
            let (g_after, _ipc_after, _, _) = mgr
                .acquire_gpu_residency_guard(
                    &cfg_mag,
                    "http://127.0.0.1:10100/inference/v1",
                    ActiveGpuLane::Magnitude,
                    "qwen4-35b-a3b",
                )
                .await
                .unwrap();
            assert_eq!(
                g_after.last_magnitude_model.as_deref(),
                Some("qwen4-35b-a3b"),
                "Codex R36 P2 #10: unchanged Magnitude IPC state must preserve warm model across slow-path sync!"
            );
            assert!(
                g_after.magnitude_confirmed_resident && g_after.last_magnitude_confirmed_at.is_some(),
                "Codex R36 P2 #10: unchanged Magnitude IPC state must preserve warm confirmation timestamp!"
            );
            assert!(
                g_after.unresolved_magnitude_origins.is_empty(),
                "Codex R36 P2 #10: unchanged Magnitude IPC state must NOT pollute unresolved_magnitude_origins!"
            );
        }

        // Part B (Codex R36 P1 #1): Delete the IPC state file and invoke `record_ollama_load_succeeded`
        // with a STALE `expected_epoch`. Even though it returns early on epoch mismatch, it MUST
        // re-anchor the retained Magnitude origin `:10100` to disk before releasing the exclusive lock!
        let _ = std::fs::remove_file(&state_file);
        mgr.record_ollama_load_succeeded(
            "http://127.0.0.1:11434",
            "qwen3.5:9b",
            PreloadCheckState::ConfirmedAbsent,
            999_999,
        )
        .await
        .unwrap();
        let reanchored: GpuIpcStateRecord =
            serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        assert_eq!(
            reanchored.last_magnitude_origin.as_deref(),
            Some("http://127.0.0.1:10100"),
            "Codex R36 P1 #1: record_ollama_load_succeeded MUST re-anchor lost Magnitude origin even on epoch mismatch!"
        );
        assert!(
            reanchored
                .unresolved_magnitude_origins
                .iter()
                .any(|o| o == "http://127.0.0.1:10100"),
            "Codex R36 P1 #1: unresolved_magnitude_origins must retain :10100 on disk!"
        );

        let _ = std::fs::remove_dir_all(&lock_dir);
    }

    #[tokio::test]
    async fn codex_r37_ipc_rollback_preserves_live_foreign_managed_pid_and_blocks_magnitude() {
        let mock_ol = spawn_empty_ollama_mock().await;
        let lock_dir = std::env::temp_dir().join(format!(
            "equinox_r37_managed_{}",
            uuid::Uuid::new_v4().simple()
        ));
        let _ = std::fs::create_dir_all(&lock_dir);
        let lock_path = lock_dir.join("gpu.lock");
        let state_file = CrossProcessGpuLock::state_path_for(&lock_path);

        // Use our own alive OS PID to represent a foreign process's live `llama-server`
        // (mgr has `inner.managed == None`, so `local_live_managed_pid == None != foreign_pid`!).
        let live_foreign_pid = std::process::id();
        let mut cfg_mag = crate::config::EquinoxConfig::default().local_engine;
        cfg_mag.endpoint = "http://127.0.0.1:10100/inference/v1".into();
        cfg_mag.model = "qwen4-35b-a3b".into();
        let mgr = LocalEngineManager::new_for_test(&cfg_mag, Some(16_384), Some(mock_ol.clone()))
            .with_ipc_lock_path(lock_path.clone())
            .with_ram_available_override_mb(65_536);

        // Advance IPC chain across 3 revisions with live `managed_pid = Some(live_foreign_pid)`!
        let mut high_rec_opt = None;
        for _ in 0..3 {
            let mut lk = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
                .await
                .unwrap()
                .unwrap();
            lk.write_state(ActiveGpuLane::ManagedLlama, Some(live_foreign_pid))
                .unwrap();
            let mut w = mgr.residency_lock.write().await;
            sync_residency_from_authoritative_ipc(&mut w, &lk);
            commit_ipc_sync(&mut w, &lk);
            high_rec_opt = Some(
                serde_json::from_slice::<GpuIpcStateRecord>(&std::fs::read(&state_file).unwrap())
                    .unwrap(),
            );
        }
        let high_rec = high_rec_opt.unwrap();
        assert_eq!(high_rec.managed_pid, Some(live_foreign_pid));

        // Roll back the IPC file to an earlier same-chain revision BEFORE llama-server started (`managed_pid: None`).
        let rolled_back = GpuIpcStateRecord {
            lane: "none".into(),
            managed_pid: None,
            state_revision: high_rec.state_revision.saturating_sub(2),
            state_nonce: Some("older-pre-llama-nonce".into()),
            ..high_rec.clone()
        };
        std::fs::write(&state_file, serde_json::to_vec(&rolled_back).unwrap()).unwrap();

        // Attempting to acquire Magnitude MUST fail closed against the retained live foreign PID
        // AND re-anchor `managed_pid` on disk above the high-water mark!
        let mag_res = mgr
            .acquire_gpu_residency_guard(
                &cfg_mag,
                "http://127.0.0.1:10100/inference/v1",
                ActiveGpuLane::Magnitude,
                "qwen4-35b-a3b",
            )
            .await;
        assert!(
            mag_res.is_err(),
            "Codex R37 P1 #2: IPC rollback MUST NOT allow Magnitude alongside a previously observed live foreign llama-server!"
        );
        let reanchored: GpuIpcStateRecord =
            serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        assert_eq!(
            reanchored.managed_pid,
            Some(live_foreign_pid),
            "Codex R37 P1 #2: live foreign managed_pid must be re-anchored on disk after rollback!"
        );
        assert!(reanchored.state_revision > high_rec.state_revision);

        // Part B (Codex R38 P1 #2): Roll back to a DIFFERENT, DEAD managed PID (not just `None`!)
        // -> MUST NOT overwrite the previously observed live PID with the dead PID!
        let rolled_back_dead = GpuIpcStateRecord {
            lane: "managed_llama".into(),
            managed_pid: Some(999_999_991),
            state_revision: high_rec.state_revision.saturating_sub(1),
            state_nonce: Some("older-dead-llama-nonce".into()),
            ..high_rec.clone()
        };
        std::fs::write(&state_file, serde_json::to_vec(&rolled_back_dead).unwrap()).unwrap();
        let mag_res_dead = mgr
            .acquire_gpu_residency_guard(
                &cfg_mag,
                "http://127.0.0.1:10100/inference/v1",
                ActiveGpuLane::Magnitude,
                "qwen4-35b-a3b",
            )
            .await;
        assert!(
            mag_res_dead.is_err(),
            "Codex R38 P1 #2: IPC rollback containing a DIFFERENT dead PID MUST NOT discard the live foreign PID!"
        );
        let reanchored_dead: GpuIpcStateRecord =
            serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        assert_eq!(
            reanchored_dead.managed_pid,
            Some(live_foreign_pid),
            "Codex R38 P1 #2: live foreign PID must overwrite rolled-back dead PID during re-anchor!"
        );
        assert!(reanchored_dead.state_revision > reanchored.state_revision);

        let _ = std::fs::remove_dir_all(&lock_dir);
    }

    #[tokio::test]
    async fn codex_r45_ram_rejected_custom_magnitude_origin_is_not_published() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let lock_dir = std::env::temp_dir().join(format!(
            "eqx_r45_mag_ram_{}",
            uuid::Uuid::new_v4()
        ));
        let lock_path = lock_dir.join("gpu.lock");
        let state_file = CrossProcessGpuLock::state_path_for(&lock_path);
        let ollama_base = spawn_empty_ollama_mock().await;

        let mag_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mag_port = mag_listener.local_addr().unwrap().port();
        let mag_ep = format!("http://127.0.0.1:{mag_port}/inference/v1");
        let mag_srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = mag_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let body = if req.starts_with("GET /inference/v1/models") {
                        r#"{"data":[{"id":"qwen4-35b-a3b"}]}"#
                    } else {
                        r#"{"service":"magnitude-acn","id":"boot-r45","pid":4501,"state":{"_tag":"Ready"}}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                });
            }
        });

        let mut cfg_mag = crate::config::EquinoxConfig::default().local_engine;
        cfg_mag.mode = "external".into();
        cfg_mag.endpoint = mag_ep.clone();
        cfg_mag.model = "qwen4-35b-a3b".into();

        let mgr = LocalEngineManager::new_for_test(&cfg_mag, Some(16_384), Some(ollama_base.clone()))
            .with_ipc_lock_path(lock_path.clone())
            .with_ram_available_override_mb(1024);

        // Codex R46 P2 #5: Exercise the EXACT under-lock slow-path RAM rejection (as if preflight
        // passed and RAM dropped while waiting for the GPU residency lock!), proving NEITHER
        // `active_lane = Magnitude` NOR `last_magnitude_origin` NOR `last_reconciled_at` is
        // published on rejection!
        let err = mgr
            .acquire_gpu_residency_guard_inner(
                &cfg_mag,
                &mag_ep,
                ActiveGpuLane::Magnitude,
                "qwen4-35b-a3b",
                true,
            )
            .await
            .err()
            .expect("expected low-RAM rejection")
            .to_string();
        assert!(
            err.contains("Proteção anti-crash"),
            "Under-lock low-RAM custom Magnitude cold load must be rejected, got: {err}"
        );
        {
            let r = mgr.residency_lock.read().await;
            assert_eq!(
                r.last_magnitude_origin, None,
                "Codex R45/R46 P2 #5/#8: RAM-rejected custom Magnitude origin MUST NOT be published in memory!"
            );
            assert_eq!(
                r.active_lane,
                ActiveGpuLane::None,
                "Codex R46 P2 #5: under-lock RAM rejection MUST NOT publish active_lane=Magnitude!"
            );
            assert_eq!(
                r.last_reconciled_at, None,
                "Codex R46 P2 #5: under-lock RAM rejection MUST NOT stamp last_reconciled_at!"
            );
            assert!(r.unresolved_magnitude_origins.is_empty());
        }
        if let Ok(raw) = std::fs::read(&state_file) {
            let rec: GpuIpcStateRecord = serde_json::from_slice(&raw).unwrap();
            assert_ne!(rec.lane, "magnitude");
            assert_eq!(
                rec.last_magnitude_origin, None,
                "Codex R45 P2 #8: RAM-rejected custom Magnitude origin MUST NOT be persisted to IPC!"
            );
        }
        // Subsequent transition to Ollama MUST succeed cleanly (no false manual-stop error OR
        // synthesized default `:10100` eviction!).
        let mut cfg_ol = cfg_mag.clone();
        cfg_ol.endpoint = format!("{ollama_base}/v1");
        cfg_ol.model = "qwen3.5:9b".into();
        let ol_res = mgr
            .acquire_gpu_residency_guard(&cfg_ol, &cfg_ol.endpoint, ActiveGpuLane::Ollama, "qwen3.5:9b")
            .await;
        assert!(
            ol_res.is_ok(),
            "Codex R45/R46 P2 #5/#8: subsequent Ollama transition must NOT be blocked by an unadmitted custom Magnitude origin: {:?}",
            ol_res.err()
        );

        // Codex R46 P2 #6: Also verify single-lock exact-epoch rollback rejects a stale epoch!
        drop(ol_res);
        let (g_ok, ipc_ok, _, ep_ok, newly_pub) = mgr
            .acquire_gpu_residency_guard_inner(
                &cfg_mag,
                &mag_ep,
                ActiveGpuLane::Magnitude,
                "qwen4-35b-a3b",
                false,
            )
            .await
            .unwrap();
        assert!(newly_pub);
        let rev_ok = g_ok.last_synced_ipc_revision;
        let nonce_ok = g_ok.last_synced_ipc_nonce.clone();
        let chain_ok = g_ok.last_synced_ipc_chain_id.clone();
        drop(ipc_ok);
        drop(g_ok);
        // Stale epoch, empty model, wrong model, wrong IPC nonce, AND IPC timeout MUST ALL leave
        // state, pending model, AND ownership_epoch completely unchanged (Codex R46/R47 P2 #6)!
        let orig_mag = LocalEngineManager::magnitude_origin_from_endpoint(&mag_ep);
        let assert_unchanged = |r: &ResidencyState, label: &str| {
            assert_eq!(r.active_lane, ActiveGpuLane::Magnitude, "{label}: lane mutated");
            assert_eq!(r.ownership_epoch, ep_ok, "{label}: epoch advanced");
            assert_eq!(
                r.last_magnitude_pending_model.as_deref(),
                Some("qwen4-35b-a3b"),
                "{label}: pending model cleared"
            );
            assert_eq!(r.last_magnitude_origin, orig_mag, "{label}: origin cleared");
        };
        mgr.rollback_provisional_magnitude_origin_bounded(
            ep_ok.wrapping_sub(1),
            rev_ok,
            nonce_ok.clone(),
            chain_ok.clone(),
            "qwen4-35b-a3b",
            orig_mag.clone(),
            Duration::from_secs(1),
        )
        .await;
        assert_unchanged(&*mgr.residency_lock.read().await, "stale epoch");

        mgr.rollback_provisional_magnitude_origin_bounded(
            ep_ok,
            rev_ok,
            nonce_ok.clone(),
            chain_ok.clone(),
            "",
            orig_mag.clone(),
            Duration::from_secs(1),
        )
        .await;
        assert_unchanged(&*mgr.residency_lock.read().await, "empty model");

        mgr.rollback_provisional_magnitude_origin_bounded(
            ep_ok,
            rev_ok,
            nonce_ok.clone(),
            chain_ok.clone(),
            "wrong-model-70b",
            orig_mag.clone(),
            Duration::from_secs(1),
        )
        .await;
        assert_unchanged(&*mgr.residency_lock.read().await, "wrong model");

        mgr.rollback_provisional_magnitude_origin_bounded(
            ep_ok,
            rev_ok,
            Some("wrong-nonce".to_string()),
            chain_ok.clone(),
            "qwen4-35b-a3b",
            orig_mag.clone(),
            Duration::from_secs(1),
        )
        .await;
        assert_unchanged(&*mgr.residency_lock.read().await, "wrong IPC nonce");

        // Hold exclusive IPC lock so rollback hits IPC acquisition timeout -> must leave state intact!
        let _held_ipc = CrossProcessGpuLock::acquire(Some(lock_path.clone()), true)
            .await
            .unwrap()
            .unwrap();
        mgr.rollback_provisional_magnitude_origin_bounded(
            ep_ok,
            rev_ok,
            nonce_ok.clone(),
            chain_ok.clone(),
            "qwen4-35b-a3b",
            orig_mag.clone(),
            Duration::from_millis(60),
        )
        .await;
        assert_unchanged(&*mgr.residency_lock.read().await, "IPC timeout");
        drop(_held_ipc);

        // Exact matching `(ep_ok, rev_ok, nonce_ok, chain_ok, model)` rolls back cleanly in ONE lock!
        mgr.rollback_provisional_magnitude_origin_bounded(
            ep_ok,
            rev_ok,
            nonce_ok,
            chain_ok,
            "qwen4-35b-a3b",
            orig_mag,
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(mgr.residency_lock.read().await.active_lane, ActiveGpuLane::None);
        assert_eq!(mgr.residency_lock.read().await.last_magnitude_origin, None);

        mag_srv.abort();
        let _ = std::fs::remove_dir_all(&lock_dir);
    }
}
