use crate::catalog;
use crate::config::{self, EquinoxConfig, which_binary};
use crate::db::Db;
use crate::llm::LocalEngineManager;
use crate::notify;
use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::sync::{RwLock, broadcast};

static NEXT_INSTALL_JOB_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_INSTALL_REVISION: AtomicU64 = AtomicU64::new(1);
static ACTIVATION_GENERATION: AtomicU64 = AtomicU64::new(0);
static SETUP_STATUS_REVISION: AtomicU64 = AtomicU64::new(1);
static DAEMON_INSTANCE_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();

pub fn current_setup_revision() -> u64 {
    SETUP_STATUS_REVISION.load(Ordering::SeqCst)
}

pub(crate) fn bump_setup_revision_counter() -> u64 {
    SETUP_STATUS_REVISION.fetch_add(1, Ordering::SeqCst) + 1
}

/// C18-M03: Monotonic revision covering ALL serialized `SetupStatus` fields (engine AND non-engine
/// settings: terse mode, offload mode, protocols, hooks, autostart, shortcuts, provider connections).
pub fn bump_setup_revision() -> u64 {
    let rev = bump_setup_revision_counter();
    crate::warm_cache::evict_prefix("setup");
    rev
}

fn next_install_job_id() -> u64 {
    NEXT_INSTALL_JOB_ID.fetch_add(1, Ordering::SeqCst)
}

pub(crate) fn next_install_revision() -> u64 {
    NEXT_INSTALL_REVISION.fetch_add(1, Ordering::SeqCst)
}

/// M4 + C10-M01: Monotonic generation assigned INSIDE `cfg_lock.write()` at activation config commit time so
/// slow/out-of-order backend discovery or delayed downloads from an earlier activation A can NEVER overwrite B!
pub(crate) fn next_activation_generation() -> u64 {
    ACTIVATION_GENERATION.fetch_add(1, Ordering::SeqCst) + 1
}

/// C10-M01 + C11-M01 + C12-L02: Centralized write-locked `local_engine` commit helper shared by
/// `PUT /api/config/local-engine`, setup activation handlers, uninstalls, and CLI onboarding so
/// EVERY effective local-engine mutation atomically increments persisted `local_engine.config_revision`
/// BEFORE running `mutate` (so returned cloned configs reflect the exact committed disk revision!),
/// persists `config.toml`, AND advances `ACTIVATION_GENERATION` while holding `cfg_lock.write()`!
pub(crate) fn commit_local_engine_mutation<T, F>(
    cfg: &mut EquinoxConfig,
    mutate: F,
) -> Result<(T, u64)>
where
    F: FnOnce(&mut EquinoxConfig) -> Result<T>,
{
    let val = cfg.mutate_locked(|c| {
        c.local_engine.config_revision = c.local_engine.config_revision.saturating_add(1);
        mutate(c)
    })?;
    let act_gen = next_activation_generation();
    Ok((val, act_gen))
}

/// C11-M01 + C12-L02: Conditional activation commit enforcing BOTH in-process `ACTIVATION_GENERATION`
/// AND cross-process persisted `local_engine.config_revision` inside the file-locked config transaction!
/// Increments `config_revision` BEFORE calling `mutate` so cloned snapshots carry the committed revision.
/// Returns `Ok(None)` without overwriting disk when either an in-process PUT/activation OR an
/// independent external CLI process modified `local_engine` after `expected_act_gen / expected_disk_rev`!
pub(crate) fn commit_local_engine_mutation_if_unmodified<T, F>(
    cfg: &mut EquinoxConfig,
    expected_act_gen: u64,
    expected_disk_rev: u64,
    mutate: F,
) -> Result<Option<(T, u64)>>
where
    F: FnOnce(&mut EquinoxConfig) -> Result<T>,
{
    if current_activation_generation() != expected_act_gen {
        return Ok(None);
    }
    let val_opt = cfg.try_mutate_locked(|c| {
        if c.local_engine.config_revision != expected_disk_rev {
            return Ok(None);
        }
        c.local_engine.config_revision = c.local_engine.config_revision.saturating_add(1);
        let out = mutate(c)?;
        Ok(Some(out))
    })?;
    match val_opt {
        Some(val) => {
            let act_gen = next_activation_generation();
            Ok(Some((val, act_gen)))
        }
        None => Ok(None),
    }
}

#[cfg(test)]
pub(crate) fn commit_local_engine_mutation_if_unmodified_at<T, F>(
    cfg: &mut EquinoxConfig,
    path: &std::path::Path,
    expected_act_gen: u64,
    expected_disk_rev: u64,
    mutate: F,
) -> Result<Option<(T, u64)>>
where
    F: FnOnce(&mut EquinoxConfig) -> Result<T>,
{
    if current_activation_generation() != expected_act_gen {
        return Ok(None);
    }
    let val_opt = EquinoxConfig::try_mutate_locked_at(cfg, path, |c| {
        if c.local_engine.config_revision != expected_disk_rev {
            return Ok(None);
        }
        c.local_engine.config_revision = c.local_engine.config_revision.saturating_add(1);
        let out = mutate(c)?;
        Ok(Some(out))
    })?;
    match val_opt {
        Some(val) => {
            let act_gen = next_activation_generation();
            Ok(Some((val, act_gen)))
        }
        None => Ok(None),
    }
}

pub(crate) fn current_activation_generation() -> u64 {
    ACTIVATION_GENERATION.load(Ordering::SeqCst)
}

pub(crate) fn daemon_instance_id() -> String {
    DAEMON_INSTANCE_ID
        .get_or_init(|| uuid::Uuid::new_v4().to_string())
        .clone()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallJobState {
    pub state: String, // "idle" | "running" | "done" | "error"
    pub percent: u8,
    pub step: String,
    pub message: String,
    #[serde(default)]
    pub job_id: u64,
    /// M-08: Process-unique daemon instance ID so frontend merges cleanly across daemon restarts!
    #[serde(default)]
    pub instance_id: String,
    /// M-08: Strictly monotonic revision incremented on EVERY state mutation (including instant
    /// activations!) so stale snapshots can NEVER overwrite newer completions or activations!
    #[serde(default)]
    pub revision: u64,
    /// L-04 + N-L01: Structured activation/installation outcome code for accurate PT/EN localization
    /// across both HTTP responses and SSE events (`magnitude_ready`, `magnitude_model_missing`,
    /// `magnitude_offline`, `coder_ready`, `coder_configured`, `ollama_activated`, `ollama_downloaded`,
    /// `qwen4_configured`, `qwen4_ready`, `install_error`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
}

impl Default for InstallJobState {
    fn default() -> Self {
        Self {
            state: "idle".to_string(),
            percent: 0,
            step: String::new(),
            message: String::new(),
            job_id: 0,
            instance_id: daemon_instance_id(),
            revision: 0,
            outcome_code: None,
            model_name: None,
            backend: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetupStatus {
    pub claude_installed: bool,
    pub claude_connected: bool,
    pub codex_installed: bool,
    pub codex_connected: bool,
    pub gemini_available: bool,
    pub gemini_connected: bool,
    pub protocols_synced: bool,
    pub offload_mode: String,
    pub terse_mode: String,
    pub offload_skill_installed: bool,
    pub enforce_hooks: bool,
    pub hooks_installed: bool,
    pub hooks_providers: Vec<String>,
    pub autostart_enabled: bool,
    pub ollama_installed: bool,
    pub ollama_models: Vec<String>,
    pub lmstudio_installed: bool,
    pub llama_server_installed: bool,
    #[serde(default)]
    pub magnitude_installed: bool,
    #[serde(default)]
    pub magnitude_online: bool,
    #[serde(default)]
    pub magnitude_endpoint: String,
    #[serde(default)]
    pub magnitude_models: Vec<String>,
    #[serde(default)]
    pub magnitude_model_labels: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub magnitude_hardware: Option<config::MagnitudeHardwareSnapshot>,
    #[serde(default)]
    pub coder_model: Option<String>,
    #[serde(default)]
    pub coder_endpoint: Option<String>,
    #[serde(default)]
    pub coder_backend: Option<String>,
    #[serde(default)]
    pub dual_lane_active: bool,
    #[serde(default)]
    pub model_placement: config::ModelPlacement,
    #[serde(default)]
    pub privacy_note_magnitude_pt: String,
    #[serde(default)]
    pub privacy_note_magnitude_en: String,
    pub local_ready: bool,
    /// N-M02: Separate coder-lane online readiness so primary `local_ready` and coder availability never conflate!
    #[serde(default)]
    pub coder_ready: bool,
    pub active_local_model: String,
    pub active_local_endpoint: String,
    /// M-07: Persisted primary `config.toml` endpoint (separate from runtime fallback `active_local_endpoint`)!
    #[serde(default)]
    pub configured_local_endpoint: String,
    pub install_job: InstallJobState,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DualLaneConfigReq {
    #[serde(default)]
    pub primary_endpoint: Option<String>,
    #[serde(default)]
    pub primary_model: Option<String>,
    #[serde(default)]
    pub coder_model: Option<String>,
    #[serde(default)]
    pub coder_endpoint: Option<String>,
    #[serde(default)]
    pub coder_backend: Option<String>,
    #[serde(default)]
    pub clear_coder_lane: bool,
    /// H-01: Must be explicitly set `true` (and `coder_backend = "custom"`) to allow a non-loopback endpoint.
    #[serde(default)]
    pub allow_remote_endpoint: bool,
}

pub const MAGNITUDE_PRIVACY_NOTE_PT: &str =
    "Transparência: o Magnitude executa um check horário com install ID e perfil de hardware. Para operação 100% offline sem telemetria, mantenha Ollama ou llama-server.";
pub const MAGNITUDE_PRIVACY_NOTE_EN: &str =
    "Transparency: Magnitude sends an hourly install-ID & hardware check. For 100% offline zero-telemetry inference, keep Ollama or llama-server.";

/// M-06 + C2-M04: Ensures an explicit `coder_backend` hint agrees with the SINGLE canonical
/// endpoint classification (`backend_kind_for_endpoint`) — rejecting contradictory well-known
/// presets (`:11434/inference/v1` vs `magnitude`, `:10100` vs `ollama`, etc.) while still permitting
/// custom loopback ports for Ollama / llama-server / LM Studio (`M-06`)!
pub fn validate_backend_endpoint_consistency(backend: &str, endpoint: &str) -> Result<()> {
    let want = backend.trim().to_ascii_lowercase();
    let classified = config::LocalEngineConfig::backend_kind_for_endpoint(endpoint, "external");
    match want.as_str() {
        "magnitude" => {
            if classified != "magnitude" {
                return Err(anyhow!(
                    "Inconsistência Dual-Lane: backend `magnitude` não corresponde ao endpoint `{endpoint}` (classificado como `{classified}` — use `:10100` ou `/inference/v1`)."
                ));
            }
        }
        "ollama" | "llama-server" | "lm-studio" => {
            if classified != want && classified != "custom" {
                return Err(anyhow!(
                    "Inconsistência Dual-Lane: backend `{want}` não corresponde ao endpoint `{endpoint}` (classificado como `{classified}`)."
                ));
            }
        }
        "custom" => {}
        other => {
            return Err(anyhow!(
                "Backend coder inválido `{other}` — use `ollama`, `magnitude`, `llama-server`, `lm-studio` ou `custom`."
            ));
        }
    }
    Ok(())
}

/// C12-L01: Preserves raw endpoint strings whenever they are non-empty OR contain control
/// characters (including boundary `\t` / NEL `\u{0085}`) so callers NEVER strip controls via
/// `.trim()` before reaching `validate_local_http_endpoint`!
fn raw_endpoint_opt(raw: Option<&str>) -> Option<&str> {
    raw.filter(|s| !s.trim().is_empty() || s.chars().any(|c| c.is_control()))
}

/// C12-M13: Validates optional endpoint hint for managed Qwen4 (`llama_server_qwen4`) operations.
/// Allows omitted endpoint OR the canonical managed llama-server default (`http://127.0.0.1:8080/v1`),
/// while rejecting control chars, non-loopback URLs, or custom non-managed endpoints!
fn validate_managed_qwen4_endpoint_hint(endpoint_hint: Option<&str>, action_label: &str) -> Result<()> {
    if let Some(raw_ep) = raw_endpoint_opt(endpoint_hint) {
        let norm = validate_local_http_endpoint(raw_ep, true)?;
        if !config::LocalEngineConfig::endpoints_equal(&norm, "http://127.0.0.1:8080/v1") {
            return Err(anyhow!(
                "{action_label} do modelo gerenciado Qwen4 não aceita endpoint personalizado (`{norm}`)."
            ));
        }
    }
    Ok(())
}

fn validate_local_http_endpoint(raw: &str, require_loopback: bool) -> Result<String> {
    config::LocalEngineConfig::parse_and_validate_endpoint(raw, "external", require_loopback)
}

#[cfg(test)]
pub async fn configure_dual_lane(
    cfg_lock: &Arc<RwLock<EquinoxConfig>>,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    req: DualLaneConfigReq,
) -> Result<config::LocalEngineConfig> {
    let norm_coder_backend = req
        .coder_backend
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    if let Some(ref b) = norm_coder_backend {
        if !matches!(b.as_str(), "ollama" | "magnitude" | "llama-server" | "lm-studio" | "custom") {
            return Err(anyhow!(
                "Backend coder inválido `{b}` — use `ollama`, `magnitude`, `llama-server`, `lm-studio` ou `custom`."
            ));
        }
    }

    // H-01 + C12-L01: Pass raw untrimmed endpoints to validator so boundary controls are rejected!
    let norm_primary_ep = match raw_endpoint_opt(req.primary_endpoint.as_deref()) {
        Some(ep) => Some(validate_local_http_endpoint(ep, !req.allow_remote_endpoint)?),
        None => None,
    };
    let coder_require_loopback = !(req.allow_remote_endpoint && norm_coder_backend.as_deref() == Some("custom"));
    let norm_coder_ep = match raw_endpoint_opt(req.coder_endpoint.as_deref()) {
        Some(ep) => Some(validate_local_http_endpoint(ep, coder_require_loopback)?),
        None => None,
    };

    if let (Some(b), Some(ep)) = (norm_coder_backend.as_deref(), norm_coder_ep.as_deref()) {
        validate_backend_endpoint_consistency(b, ep)?;
    }

    let (saved, act_gen) = configure_dual_lane_inner(cfg_lock, req, norm_coder_backend, norm_primary_ep, norm_coder_ep).await?;

    let _ = engine.status(&saved).await;
    EquinoxConfig::invalidate_quota_caches();
    bump_setup_revision();
    crate::warm_cache::evict_prefix("topology");
    crate::warm_cache::evict_prefix("adaptive");
    crate::warm_cache::evict_prefix("models:");
    if current_activation_generation() == act_gen {
        let _ = tx.send(json!({"type": "setup_updated", "data": {"dual_lane_active": saved.is_dual_lane_active()}}).to_string());
    }
    Ok(saved)
}

/// F-M03 + C10-M02: Dual-lane configuration entrypoint returning `(saved_config, status, act_gen, superseded)`
/// with a SINGLE status probe and final generation check performed AFTER the last async operation so
/// `POST /api/setup/dual-lane` NEVER probes twice or returns stale `superseded: false`!
pub async fn configure_dual_lane_with_status(
    cfg_lock: &Arc<RwLock<EquinoxConfig>>,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    req: DualLaneConfigReq,
) -> Result<(config::LocalEngineConfig, crate::llm::EngineRuntimeStatus, u64, bool)> {
    let (saved, status, act_gen) = configure_dual_lane_with_gen(cfg_lock, engine, tx, req).await?;
    let superseded = current_activation_generation() != act_gen;
    Ok((saved, status, act_gen, superseded))
}

async fn configure_dual_lane_inner(
    cfg_lock: &Arc<RwLock<EquinoxConfig>>,
    req: DualLaneConfigReq,
    norm_coder_backend: Option<String>,
    norm_primary_ep: Option<String>,
    norm_coder_ep: Option<String>,
) -> Result<(config::LocalEngineConfig, u64)> {
    let mut cfg = cfg_lock.write().await;
    let (saved, act_gen) = commit_local_engine_mutation(&mut cfg, |c| {
        let prev_eff_coder_id = c.local_engine.effective_coder_identity();

        if let Some(ref ep) = norm_primary_ep {
            let next_mode = if config::LocalEngineConfig::is_magnitude_endpoint(ep) {
                Some("external")
            } else if config::LocalEngineConfig::is_ollama_endpoint(ep)
                && c.local_engine.mode == "managed_llama_server"
            {
                Some("auto")
            } else {
                None
            };
            c.local_engine.set_primary_endpoint(ep.clone(), next_mode);
        }
        if let Some(ref pm) = req.primary_model {
            let t = pm.trim();
            if !t.is_empty() {
                c.local_engine.model = t.to_string();
            }
        }
        if req.clear_coder_lane {
            c.local_engine.clear_coder_lane();
        } else {
            if let Some(ref cm) = req.coder_model {
                let t = cm.trim();
                c.local_engine.coder_model = if t.is_empty() { None } else { Some(t.to_string()) };
            }
            // M-06 + M-03: Changing `coder_backend` without an explicit `coder_endpoint` ALWAYS updates
            // to the new backend's canonical endpoint. Switching to `"custom"` without an explicit endpoint
            // ONLY preserves an existing endpoint if the lane was ALREADY `"custom"`!
            if let Some(ref cep) = norm_coder_ep {
                c.local_engine.coder_endpoint = Some(cep.clone());
            } else if let Some(ref b) = norm_coder_backend {
                if let Some(default_ep) = config::LocalEngineConfig::default_endpoint_for_backend(b) {
                    c.local_engine.coder_endpoint = Some(default_ep.to_string());
                } else if b == "custom" {
                    let already_custom = c
                        .local_engine
                        .coder_backend
                        .as_deref()
                        .map(|cb| cb.eq_ignore_ascii_case("custom"))
                        .unwrap_or(false);
                    let has_ep = c
                        .local_engine
                        .coder_endpoint
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .is_some();
                    if !already_custom || !has_ep {
                        return Err(anyhow!(
                            "Backend `custom` exige informar um `coder_endpoint` explícito."
                        ));
                    }
                }
            }
            if let Some(ref b) = norm_coder_backend {
                c.local_engine.coder_backend = Some(b.clone());
            } else if let Some(ref cep) = c.local_engine.coder_endpoint {
                c.local_engine.coder_backend = Some(
                    config::LocalEngineConfig::backend_kind_for_endpoint(cep, "external").to_string(),
                );
            }
            // Final consistency guard against any retained stale combination (`M-06`)
            if let (Some(ref b), Some(ref cep)) = (
                c.local_engine.coder_backend.as_deref(),
                c.local_engine.coder_endpoint.as_deref(),
            ) {
                validate_backend_endpoint_consistency(b, cep)?;
            }
            let next_eff_coder_id = c.local_engine.effective_coder_identity();
            if next_eff_coder_id != prev_eff_coder_id {
                c.local_engine.coder_api_key = None;
            }
        }
        Ok(c.local_engine.clone())
    })?;
    Ok((saved, act_gen))
}

async fn configure_dual_lane_with_gen(
    cfg_lock: &Arc<RwLock<EquinoxConfig>>,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    req: DualLaneConfigReq,
) -> Result<(config::LocalEngineConfig, crate::llm::EngineRuntimeStatus, u64)> {
    let norm_coder_backend = match req.coder_backend.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            let b = raw.to_ascii_lowercase();
            if !matches!(b.as_str(), "ollama" | "magnitude" | "llama-server" | "lm-studio" | "custom") {
                return Err(anyhow!(
                    "Backend coder inválido: `{raw}`. Use ollama, magnitude, llama-server, lm-studio ou custom."
                ));
            }
            Some(b)
        }
        None => None,
    };
    let norm_primary_ep = match raw_endpoint_opt(req.primary_endpoint.as_deref()) {
        Some(ep) => Some(validate_local_http_endpoint(ep, !req.allow_remote_endpoint)?),
        None => None,
    };
    let coder_require_loopback = !(req.allow_remote_endpoint && norm_coder_backend.as_deref() == Some("custom"));
    let norm_coder_ep = match raw_endpoint_opt(req.coder_endpoint.as_deref()) {
        Some(ep) => Some(validate_local_http_endpoint(ep, coder_require_loopback)?),
        None => None,
    };
    if let (Some(b), Some(ep)) = (norm_coder_backend.as_deref(), norm_coder_ep.as_deref()) {
        validate_backend_endpoint_consistency(b, ep)?;
    }
    // Track 2: 1-click zero-config Magnitude Dual-Lane — if caller asks for `coder_backend = "magnitude"`
    // without naming a model/endpoint, auto-select the discovered Magnitude endpoint & best available MoE model.
    let mut eff_req = req;
    let mut eff_coder_ep = norm_coder_ep;
    if norm_coder_backend.as_deref() == Some("magnitude") && !eff_req.clear_coder_lane {
        let needs_model = eff_req
            .coder_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none();
        let needs_ep = eff_coder_ep.is_none();
        if needs_model || needs_ep {
            let cur_cfg = cfg_lock.read().await.clone();
            let eng_snap = engine.status(&cur_cfg.local_engine).await;
            let (mag_backend, mag_ep) = LocalEngineManager::find_magnitude_backend_for_config(
                &eng_snap.discovered_backends,
                &cur_cfg.local_engine,
            );
            if needs_ep && !mag_ep.trim().is_empty() {
                if let Ok(valid_ep) = validate_local_http_endpoint(&mag_ep, true) {
                    if validate_backend_endpoint_consistency("magnitude", &valid_ep).is_ok() {
                        eff_coder_ep = Some(valid_ep);
                    }
                }
            }
            if needs_model {
                let preferred = mag_backend
                    .and_then(|b| {
                        b.models
                            .iter()
                            .find(|m| m.to_ascii_lowercase().contains("coder"))
                            .or_else(|| b.models.first())
                            .cloned()
                    })
                    .unwrap_or_else(|| "qwen3-coder-30b-a3b".to_string());
                eff_req.coder_model = Some(preferred);
            }
        }
    }
    let (saved, act_gen) = configure_dual_lane_inner(cfg_lock, eff_req, norm_coder_backend, norm_primary_ep, eff_coder_ep).await?;
    let status = engine.status(&saved).await;
    EquinoxConfig::invalidate_quota_caches();
    bump_setup_revision();
    crate::warm_cache::evict_prefix("topology");
    crate::warm_cache::evict_prefix("adaptive");
    crate::warm_cache::evict_prefix("models:");
    if current_activation_generation() == act_gen {
        let _ = tx.send(json!({"type": "setup_updated", "data": {"dual_lane_active": saved.is_dual_lane_active()}}).to_string());
    }
    Ok((saved, status, act_gen))
}

/// C17-M03 + C18-M02 + C18-M03: Coherent `SetupStatus` snapshot envelope carrying all revision
/// guards. `coherent == true` ONLY when a retry iteration observed identical
/// `(act_gen, setup_rev, cfg_rev, job_rev, job_inst)` before and after async backend discovery.
pub struct CoherentSetupSnapshot {
    pub status: SetupStatus,
    pub act_gen: u64,
    pub setup_rev: u64,
    pub cfg_rev: u64,
    pub job_rev: u64,
    pub job_inst: String,
    pub coherent: bool,
}

pub async fn get_setup_status_coherent(
    cfg_lock: &Arc<RwLock<EquinoxConfig>>,
    engine: &LocalEngineManager,
    job: &Arc<RwLock<InstallJobState>>,
) -> CoherentSetupSnapshot {
    for attempt in 0..5 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let g0 = current_activation_generation();
        let s0 = current_setup_revision();
        let cfg_snap = cfg_lock.read().await.clone();
        let rev0 = cfg_snap.local_engine.config_revision;
        let j0 = job.read().await.clone();
        let status = get_setup_status_with_job(&cfg_snap, engine, j0.clone()).await;
        let g1 = current_activation_generation();
        let s1 = current_setup_revision();
        let rev1 = cfg_lock.read().await.local_engine.config_revision;
        let j1 = job.read().await.clone();
        if g1 == g0
            && s1 == s0
            && rev1 == rev0
            && j1.revision == j0.revision
            && j1.instance_id == j0.instance_id
        {
            return CoherentSetupSnapshot {
                status,
                act_gen: g0,
                setup_rev: s0,
                cfg_rev: rev0,
                job_rev: j0.revision,
                job_inst: j0.instance_id,
                coherent: true,
            };
        }
    }
    let g = current_activation_generation();
    let s = current_setup_revision();
    let cfg_snap = cfg_lock.read().await.clone();
    let rev = cfg_snap.local_engine.config_revision;
    let j = job.read().await.clone();
    let status = get_setup_status_with_job(&cfg_snap, engine, j.clone()).await;
    CoherentSetupSnapshot {
        status,
        act_gen: g,
        setup_rev: s,
        cfg_rev: rev,
        job_rev: j.revision,
        job_inst: j.instance_id,
        coherent: false,
    }
}

pub async fn get_setup_status(
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    job: &Arc<RwLock<InstallJobState>>,
) -> SetupStatus {
    let j0 = job.read().await.clone();
    get_setup_status_with_job(cfg, engine, j0).await
}

async fn get_setup_status_with_job(
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    job_snap: InstallJobState,
) -> SetupStatus {
    let eng_status = engine.status(&cfg.local_engine).await;
    // F-M06: Query the configured Ollama origin directly without gating on `which_binary("ollama")`
    // so custom ports, path-prefixed gateways, and IPv6 servers work without local CLI discovery!
    let ollama_base = resolve_configured_ollama_native_base(&cfg.local_engine);
    let ollama_probe = detect_ollama_models_probe(&ollama_base).await;
    let ollama_reachable = matches!(ollama_probe, OllamaTagsProbe::Ready(_));
    let ollama_models = resolve_ollama_models_from_probe(&ollama_base, ollama_probe);
    let ollama_installed = which_binary("ollama").is_some() || ollama_reachable;

    let home = dirs::home_dir();
    if let Some(ref h) = home {
        if let Ok(exe_path) = std::env::current_exe() {
            let exe = exe_path.to_string_lossy().replace('\\', "/");
            backfill_installed_manifest_if_exact(&h.join(".codex").join("config.toml"), &exe);
            backfill_installed_manifest_if_exact(
                &h.join(".gemini").join("antigravity").join("mcp_config.json"),
                &exe,
            );
            backfill_installed_manifest_if_exact(&h.join(".gemini").join("settings.json"), &exe);
        }
    }
    let claude_connected = home
        .as_ref()
        .map(|h| check_claude_connected(h))
        .unwrap_or(false);
    let codex_connected = home
        .as_ref()
        .map(|h| check_codex_connected(h))
        .unwrap_or(false);
    let gemini_mcp_path = home
        .as_ref()
        .map(|h| h.join(".gemini").join("antigravity").join("mcp_config.json"));
    let gemini_available = which_binary(&cfg.providers.gemini_bin).is_some()
        || gemini_mcp_path.as_ref().map(|p| p.exists()).unwrap_or(false);
    let gemini_connected = gemini_mcp_path
        .as_ref()
        .map(|p| check_json_has_equinox(p))
        .unwrap_or(false);

    let (hooks_installed, hooks_providers) = check_hooks_status();
    let magnitude_installed = LocalEngineManager::find_magnitude_bin().is_some();
    // C10-M03 + C11-M04: Reuse the single credential-qualified Magnitude lookup shared across
    // runtime status, setup status, catalog recommendations, and live topology so shared
    // authenticated primary/coder endpoints NEVER lose `/models` inventory due to probe labels!
    let (mag_backend, magnitude_endpoint) = LocalEngineManager::find_magnitude_backend_for_config(
        &eng_status.discovered_backends,
        &cfg.local_engine,
    );
    let magnitude_online = mag_backend.map(|b| b.online).unwrap_or(false);
    let magnitude_models = if magnitude_online {
        mag_backend.map(|b| b.models.clone()).unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut magnitude_model_labels = if magnitude_online {
        crate::llm::fetch_magnitude_model_labels(&magnitude_endpoint).await
    } else {
        std::collections::BTreeMap::new()
    };
    if let Some(cm) = cfg.local_engine.coder_model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if !magnitude_model_labels.contains_key(cm) {
            if let Some(lbl) = config::resolve_magnitude_model_label(cm) {
                magnitude_model_labels.insert(cm.to_string(), lbl);
            }
        }
    }
    let magnitude_hardware = if magnitude_installed || magnitude_online {
        config::probe_magnitude_hardware_cached_async().await
    } else {
        None
    };
    let hw_now = config::detect_hardware();
    let vram_total_mb = hw_now.gpu.as_ref().map(|g| g.vram_total_mb);
    let model_placement = cfg.estimated_model_placement(vram_total_mb);

    SetupStatus {
        claude_installed: which_binary(&cfg.providers.claude_bin).is_some(),
        claude_connected,
        codex_installed: which_binary(&cfg.providers.codex_bin).is_some(),
        codex_connected,
        gemini_available,
        gemini_connected,
        protocols_synced: check_protocols_synced(),
        offload_mode: cfg.routing.offload_mode.clone(),
        terse_mode: cfg.routing.terse_mode.clone(),
        offload_skill_installed: check_offload_skill_installed(),
        enforce_hooks: cfg.routing.enforce_hooks,
        hooks_installed,
        hooks_providers,
        autostart_enabled: is_autostart_enabled(),
        ollama_installed,
        ollama_models,
        lmstudio_installed: which_binary("lms").is_some(),
        llama_server_installed: find_llama_server_bin(cfg).is_some(),
        magnitude_installed,
        magnitude_online,
        magnitude_endpoint,
        magnitude_models,
        magnitude_model_labels,
        magnitude_hardware,
        coder_model: cfg.local_engine.coder_model.clone(),
        coder_endpoint: cfg.local_engine.coder_endpoint.clone(),
        coder_backend: cfg.local_engine.coder_backend.clone(),
        dual_lane_active: cfg.local_engine.is_dual_lane_active(),
        model_placement,
        privacy_note_magnitude_pt: MAGNITUDE_PRIVACY_NOTE_PT.to_string(),
        privacy_note_magnitude_en: MAGNITUDE_PRIVACY_NOTE_EN.to_string(),
        local_ready: eng_status.status == "ready",
        coder_ready: eng_status.coder_ready,
        active_local_model: eng_status.active_model,
        active_local_endpoint: eng_status.active_endpoint,
        configured_local_endpoint: cfg.local_engine.endpoint.clone(),
        install_job: job_snap,
    }
}

pub async fn connect_provider(
    provider: &str,
    cfg: &EquinoxConfig,
    db: &Db,
    tx: &broadcast::Sender<String>,
) -> Result<String> {
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| "equinox".to_string());
    let home = dirs::home_dir().ok_or_else(|| anyhow!("Pasta do usuário não encontrada"))?;

    let msg = match provider {
        "claude" => {
            let mut connected_parts: Vec<&str> = Vec::new();
            // 1. Claude Code CLI (~/.claude.json) — preserve pristine backup BEFORE invoking CLI
            if let Some(bin) = which_binary(&cfg.providers.claude_bin) {
                let _ = backup_pristine_once(&home.join(".claude.json"))?;
                let http_url = format!("{}/mcp", cfg.base_url());
                let _ = Command::new(&bin)
                    .args(["mcp", "remove", "equinox", "-s", "user"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .output()
                    .await;

                let out = tokio::time::timeout(
                    Duration::from_secs(15),
                    Command::new(&bin)
                        .args([
                            "mcp",
                            "add",
                            "-s",
                            "user",
                            "--transport",
                            "http",
                            "equinox",
                            &http_url,
                        ])
                        .output(),
                )
                .await
                .map_err(|_| anyhow!("Tempo esgotado ao configurar o Claude Code."))?
                .context("Falha ao executar claude mcp add")?;

                if !out.status.success() {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let out2 = Command::new(&bin)
                        .args(["mcp", "add", "-s", "user", "equinox", "--", &exe, "mcp"])
                        .output()
                        .await
                        .context("Falha no fallback stdio do Claude Code")?;
                    if !out2.status.success() {
                        return Err(anyhow!(
                            "Não foi possível conectar o Claude Code automaticamente: {}",
                            stderr.trim()
                        ));
                    }
                }
                connected_parts.push("Claude Code");
            }
            // 2. Claude Desktop (claude_desktop_config.json) when installed
            if connect_claude_desktop(&exe)? {
                connected_parts.push("Claude Desktop");
            }
            if connected_parts.is_empty() {
                return Err(anyhow!("Claude Code / Claude Desktop não encontrado neste computador."));
            }
            format!(
                "{} conectado ao Equinox com sucesso! (Backup original imutável preservado). Reinicie o app/conversa do Claude para ativar.",
                connected_parts.join(" e ")
            )
        }
        "codex" => {
            let codex_dir = home.join(".codex");
            std::fs::create_dir_all(&codex_dir)?;
            let path = codex_dir.join("config.toml");
            backup_pristine_once(&path)?;
            let existing = if path.exists() {
                std::fs::read_to_string(&path)?
            } else {
                String::new()
            };
            let updated = upsert_codex_mcp_toml(&existing, &exe)?;
            atomic_write_text(&path, &updated)?;
            record_installed_manifest(&path, &exe)?;
            "Codex conectado ao Equinox via toml_edit! (Backup original imutável preservado em config.toml.equinox.orig.bak)"
                .to_string()
        }
        "gemini" => {
            let mut connected_targets: Vec<&str> = Vec::new();
            let agy_dir = home.join(".gemini").join("antigravity");
            let has_agy = which_binary("agy").is_some() || agy_dir.exists();
            let has_gemini_cli = which_binary(&cfg.providers.gemini_bin).is_some()
                || home.join(".gemini").join("settings.json").exists();

            // 1. Antigravity IDE (~/.gemini/antigravity/mcp_config.json)
            if has_agy || !has_gemini_cli {
                let path = agy_dir.join("mcp_config.json");
                upsert_json_mcp_server(&path, &exe)?;
                connected_targets.push("Antigravity");
            }
            // 2. Google Gemini CLI (~/.gemini/settings.json) when detected
            if has_gemini_cli {
                let gpath = home.join(".gemini").join("settings.json");
                upsert_json_mcp_server(&gpath, &exe)?;
                connected_targets.push("Gemini CLI");
            }
            format!(
                "{} conectado ao Equinox com sucesso! (Backup original imutável preservado em *.equinox.orig.bak)",
                connected_targets.join(" e ")
            )
        }
        other => return Err(anyhow!("Provedor desconhecido: {other}")),
    };

    let _ = db.log_event("mcp_call", provider, &format!("{provider} conectado ao Equinox"), &msg, 0, 0);
    bump_setup_revision();
    let _ = tx.send(json!({"type": "setup_updated", "data": {"provider": provider}}).to_string());
    Ok(msg)
}

/// Instant 1-click local AI activation using the configured loopback Ollama server
/// (probing live HTTP first without CLI gating, and auto-starting `ollama serve` with bound
/// `OLLAMA_HOST` ONLY on confirmed refusal for the canonical default installation!).
pub async fn activate_ollama_quick(
    cfg_lock: &Arc<RwLock<EquinoxConfig>>,
    engine: &LocalEngineManager,
    db: &Db,
    tx: &broadcast::Sender<String>,
) -> Result<Value> {
    // C11-M01: Capture activation generation & persisted config_revision BEFORE async /api/tags preflight!
    let (cfg_snap, entry_act_gen, entry_disk_rev) = {
        let guard = cfg_lock.read().await;
        (
            guard.clone(),
            current_activation_generation(),
            guard.local_engine.config_revision,
        )
    };
    let target_ep = resolve_configured_ollama_endpoint(&cfg_snap.local_engine);
    let target_base = config::LocalEngineConfig::ollama_native_api_base_from_endpoint(&target_ep)
        .unwrap_or_else(|| "http://127.0.0.1:11434".to_string());
    let is_default_inst = is_default_ollama_installation_origin(&target_base);

    // F-M06: Reuse typed probe FIRST so live custom/IPv6 servers never require CLI and HTTP 401/500
    // errors never spawn `ollama serve`!
    let models = match detect_ollama_models_probe(&target_base).await {
        OllamaTagsProbe::Ready(live) => live,
        OllamaTagsProbe::Error(e) => {
            return Err(anyhow!(
                "Erro ao consultar inventário Ollama em `{target_base}/api/tags`: {e}"
            ));
        }
        OllamaTagsProbe::ConfirmedOffline if is_default_inst => {
            let bin = which_binary("ollama")
                .ok_or_else(|| anyhow!("Ollama não está instalado neste computador."))?;
            ensure_ollama_running_at(&bin, &target_base).await?;
            detect_ollama_models_live_http(&target_base).await?
        }
        OllamaTagsProbe::ConfirmedOffline => {
            return Err(anyhow!(
                "Servidor Ollama configurado ({target_base}) está offline (conexão recusada em /api/tags)."
            ));
        }
    };

    let chosen_model = models
        .first()
        .cloned()
        .ok_or_else(|| {
            anyhow!("Ollama está online em {target_base}, mas ainda não há nenhum modelo baixado nele. Rode `ollama pull qwen2.5:7b` ou instale o Qwen4.")
        })?;

    let committed_gen = {
        let mut cfg = cfg_lock.write().await;
        commit_local_engine_mutation_if_unmodified(
            &mut cfg,
            entry_act_gen,
            entry_disk_rev,
            |c| {
                // C2-H01: Use centralized setter so changing primary origin clears stale primary api_key!
                c.local_engine.set_primary_endpoint_with_backend(
                    target_ep.clone(),
                    Some("auto"),
                    Some("ollama"),
                );
                c.local_engine.model = chosen_model.clone();
                Ok(())
            },
        )?
        .map(|(_, g)| g)
    };
    let Some(act_gen) = committed_gen else {
        return Ok(json!({
            "ok": true,
            "model": chosen_model,
            "endpoint": target_ep,
            "status": "superseded",
            "superseded": true,
        }));
    };
    EquinoxConfig::invalidate_quota_caches();
    bump_setup_revision();
    crate::warm_cache::evict_prefix("models:");

    let cfg_now = cfg_lock.read().await.clone();
    let st = engine.status(&cfg_now.local_engine).await;
    let superseded = current_activation_generation() != act_gen;
    let _ = db.log_event(
        "engine",
        "local",
        "IA Local ativada via Ollama",
        &format!("Modelo ativo: {chosen_model} (custo zero)"),
        0,
        0,
    );
    if !superseded {
        let _ = tx.send(json!({"type": "engine_updated", "data": {"status": st.status}}).to_string());
    }

    Ok(json!({
        "ok": true,
        "model": chosen_model,
        "endpoint": target_ep,
        "status": st.status,
        "superseded": superseded,
    }))
}

/// M-04: Delegates directly to the SINGLE canonical `LocalEngineConfig::resolve_llama_server_bin`
/// shared across `llm.rs`, `setup.rs`, and `hooks.rs`!
pub fn find_llama_server_bin(cfg: &EquinoxConfig) -> Option<PathBuf> {
    cfg.local_engine.resolve_llama_server_bin()
}

pub fn has_qwen4_fable_files() -> bool {
    let dir = EquinoxConfig::home_dir().join("models").join("qwen4-fable5");
    std::fs::read_dir(dir)
        .ok()
        .map(|rd| {
            rd.flatten().any(|e| {
                e.path()
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(|n| n.to_ascii_lowercase().contains("fable-5") && n.ends_with(".gguf"))
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

pub fn is_magnitude_binary_installed() -> bool {
    which_binary("magnitude").is_some()
}

/// C11-H02: Returns ALL configured Ollama endpoints across primary & coder lanes WITHOUT filtering
/// out remote/non-loopback origins, so endpoint-less uninstall NEVER mistakes a configured external
/// Ollama endpoint (e.g. `https://ollama.example:11434/v1`) for an unconfigured default IPv4 daemon!
pub(crate) fn configured_all_ollama_endpoints_unfiltered(le: &config::LocalEngineConfig) -> Vec<String> {
    let mut eps: Vec<String> = Vec::new();
    let mut seen_ids: Vec<String> = Vec::new();
    let mut push_if_ollama = |lane: &config::LocalEngineConfig| {
        if lane.mode == "managed_llama_server" {
            return;
        }
        let raw = lane.endpoint.trim();
        if raw.is_empty() {
            return;
        }
        let is_ollama = lane
            .primary_backend
            .as_deref()
            .map(|b| b.eq_ignore_ascii_case("ollama"))
            .unwrap_or(false)
            || config::LocalEngineConfig::is_ollama_endpoint(raw);
        if !is_ollama {
            return;
        }
        let norm = EquinoxConfig::try_normalize_local_endpoint(raw, &lane.mode)
            .unwrap_or_else(|_| raw.to_string());
        let id = config::LocalEngineConfig::canonical_endpoint_identity(&norm)
            .unwrap_or_else(|| norm.clone());
        if !seen_ids.contains(&id) {
            seen_ids.push(id);
            eps.push(norm);
        }
    };
    push_if_ollama(le);
    if le.coder_model.is_some() || le.coder_endpoint.is_some() {
        let coder = le.for_coder_role();
        push_if_ollama(&coder);
    }
    eps
}

/// F-H02 + F-M06: Returns all distinct configured loopback Ollama endpoints across primary & coder
/// lanes, preserving case-sensitive gateway prefixes and deduplicating by canonical endpoint identity.
pub(crate) fn configured_ollama_endpoints_distinct(le: &config::LocalEngineConfig) -> Vec<String> {
    let mut eps: Vec<String> = Vec::new();
    let mut seen_ids: Vec<String> = Vec::new();
    let mut push_if_ollama = |lane: &config::LocalEngineConfig| {
        if lane.mode == "managed_llama_server" {
            return;
        }
        let is_ollama = lane
            .primary_backend
            .as_deref()
            .map(|b| b.eq_ignore_ascii_case("ollama"))
            .unwrap_or(false)
            || config::LocalEngineConfig::is_ollama_endpoint(&lane.endpoint);
        if !is_ollama || !LocalEngineManager::is_loopback_endpoint(&lane.endpoint) {
            return;
        }
        let norm = EquinoxConfig::normalize_local_endpoint(&lane.endpoint, &lane.mode);
        if norm.is_empty() || !LocalEngineManager::is_loopback_endpoint(&norm) {
            return;
        }
        let id = config::LocalEngineConfig::canonical_endpoint_identity(&norm)
            .unwrap_or_else(|| norm.clone());
        if !seen_ids.contains(&id) {
            seen_ids.push(id);
            eps.push(norm);
        }
    };
    push_if_ollama(le);
    if le.coder_model.is_some() || le.coder_endpoint.is_some() {
        let coder = le.for_coder_role();
        push_if_ollama(&coder);
    }
    eps
}

/// F-H02 + F-M06: Resolves the canonical configured loopback Ollama `/v1` endpoint (preferring
/// primary lane, then coder lane, else default `http://127.0.0.1:11434/v1`).
pub(crate) fn resolve_configured_ollama_endpoint(le: &config::LocalEngineConfig) -> String {
    configured_ollama_endpoints_distinct(le)
        .into_iter()
        .next()
        .unwrap_or_else(|| "http://127.0.0.1:11434/v1".to_string())
}

/// F-H02 + F-M06: Resolves the canonical native Ollama API base (e.g. `http://127.0.0.1:18080/Team`)
/// from the configured loopback Ollama endpoint.
pub(crate) fn resolve_configured_ollama_native_base(le: &config::LocalEngineConfig) -> String {
    let ep = resolve_configured_ollama_endpoint(le);
    config::LocalEngineConfig::ollama_native_api_base_from_endpoint(&ep)
        .unwrap_or_else(|| "http://127.0.0.1:11434".to_string())
}

/// N-M01 + H-08 + F-H02: Shared backend- AND endpoint-qualified active-target collector reused across
/// curated catalog generation, catalog enrichment, AND live Hugging Face search so EVERY view respects
/// BOTH backend identity AND case-sensitive gateway endpoint identity!
pub(crate) fn collect_active_catalog_targets(
    cfg: &EquinoxConfig,
    eng_st: &crate::llm::EngineRuntimeStatus,
    catalog_ollama_endpoint: &str,
) -> (Vec<(String, String, String)>, Vec<String>) {
    let primary_ep_for_kind = if eng_st.status == "ready" && !eng_st.active_endpoint.trim().is_empty() {
        eng_st.active_endpoint.clone()
    } else {
        EquinoxConfig::normalize_local_endpoint(&cfg.local_engine.endpoint, &cfg.local_engine.mode)
    };
    let primary_matches_cfg = {
        let norm_cfg = EquinoxConfig::normalize_local_endpoint(&cfg.local_engine.endpoint, &cfg.local_engine.mode);
        !norm_cfg.is_empty()
            && config::LocalEngineConfig::endpoints_equal(&primary_ep_for_kind, &norm_cfg)
    };
    let primary_backend_id = if primary_matches_cfg {
        cfg.local_engine
            .primary_backend
            .clone()
            .unwrap_or_else(|| {
                config::LocalEngineConfig::backend_kind_for_endpoint(
                    &primary_ep_for_kind,
                    &cfg.local_engine.mode,
                )
                .to_string()
            })
    } else {
        config::LocalEngineConfig::backend_kind_for_endpoint(
            &primary_ep_for_kind,
            &cfg.local_engine.mode,
        )
        .to_string()
    };
    let primary_model_id = if eng_st.status == "ready" && !eng_st.active_model.trim().is_empty() {
        eng_st.active_model.clone()
    } else {
        cfg.local_engine.model.clone()
    };
    let coder_lane = cfg.local_engine.for_coder_role();
    let coder_ep = EquinoxConfig::normalize_local_endpoint(&coder_lane.endpoint, &coder_lane.mode);
    let coder_backend_id = coder_lane
        .primary_backend
        .clone()
        .unwrap_or_else(|| {
            config::LocalEngineConfig::backend_kind_for_endpoint(
                &coder_ep,
                &coder_lane.mode,
            )
            .to_string()
        });
    let coder_model_id = coder_lane.model.clone();
    let mut active_triples: Vec<(String, String, String)> = Vec::new();
    if !primary_model_id.trim().is_empty() {
        active_triples.push((primary_backend_id, primary_ep_for_kind, primary_model_id));
    }
    if cfg.local_engine.is_dual_lane_active() && !coder_model_id.trim().is_empty() {
        active_triples.push((coder_backend_id, coder_ep, coder_model_id));
    }
    let active_ollama_models: Vec<String> = active_triples
        .iter()
        .filter(|(b, ep, _)| {
            b.eq_ignore_ascii_case("ollama")
                && config::LocalEngineConfig::endpoints_equal(ep, catalog_ollama_endpoint)
        })
        .map(|(_, _, m)| m.clone())
        .collect();
    (active_triples, active_ollama_models)
}

pub async fn recommend_catalog(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    use_case: &str,
    force_refresh: bool,
) -> catalog::CatalogResponse {
    let hw = config::detect_hardware();
    let eng_st = engine.status(&cfg.local_engine).await;
    // F-H02 + F-M06: Query configured Ollama endpoint directly without CLI gating and stamp canonical
    // `target_endpoint` on every catalog recommendation & HF gem!
    let catalog_ollama_ep = resolve_configured_ollama_endpoint(&cfg.local_engine);
    let catalog_ollama_base = config::LocalEngineConfig::ollama_native_api_base_from_endpoint(&catalog_ollama_ep)
        .unwrap_or_else(|| "http://127.0.0.1:11434".to_string());
    let installed_ollama = detect_ollama_models_at(&catalog_ollama_base).await;
    // C11-M04: Reuse shared credential-qualified Magnitude lookup so catalog agrees with Studio & topology!
    let (mag_backend, catalog_magnitude_ep) = LocalEngineManager::find_magnitude_backend_for_config(
        &eng_st.discovered_backends,
        &cfg.local_engine,
    );
    let installed_magnitude: Vec<String> = mag_backend
        .filter(|b| b.online)
        .map(|b| b.models.clone())
        .unwrap_or_default();
    let (active_triples, active_ollama_models) =
        collect_active_catalog_targets(cfg, &eng_st, &catalog_ollama_ep);
    let active_refs: Vec<(&str, &str, &str)> = active_triples
        .iter()
        .map(|(b, ep, m)| (b.as_str(), ep.as_str(), m.as_str()))
        .collect();
    let base = catalog::recommend_for_hardware_with_endpoint_identity(
        &hw,
        use_case,
        &installed_ollama,
        &installed_magnitude,
        &active_refs,
        &catalog_ollama_ep,
        &catalog_magnitude_ep,
        has_qwen4_fable_files(),
    );
    let mut enriched = crate::model_intel::enrich_catalog_response(
        db,
        cfg,
        base,
        &installed_ollama,
        &active_ollama_models,
        force_refresh,
    )
    .await;
    if is_magnitude_binary_installed() || mag_backend.map(|b| b.online).unwrap_or(false) {
        let live_mag = config::probe_magnitude_recommendations_cached_async(force_refresh).await;
        catalog::apply_live_magnitude_recommendations(
            &mut enriched,
            &live_mag,
            &installed_magnitude,
            cfg.local_engine.coder_model.as_deref(),
            &catalog_magnitude_ep,
        );
    }
    for gem in &mut enriched.hf_gems {
        gem.target_endpoint = Some(catalog_ollama_ep.clone());
    }
    enriched
}

pub async fn search_hf_models_for_hardware(
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    query: &str,
) -> Vec<catalog::HfDiscoveredGem> {
    let hw = config::detect_hardware();
    let eng_st = engine.status(&cfg.local_engine).await;
    // F-H02 + F-M06: Query configured Ollama endpoint directly without CLI gating!
    let catalog_ollama_ep = resolve_configured_ollama_endpoint(&cfg.local_engine);
    let catalog_ollama_base = config::LocalEngineConfig::ollama_native_api_base_from_endpoint(&catalog_ollama_ep)
        .unwrap_or_else(|| "http://127.0.0.1:11434".to_string());
    let ollama_models = detect_ollama_models_at(&catalog_ollama_base).await;
    // N-M01 + F-H02: Reuse backend- & endpoint-qualified active Ollama targets in live HF search too!
    let (active_triples, active_ollama_models) =
        collect_active_catalog_targets(cfg, &eng_st, &catalog_ollama_ep);
    let active_refs: Vec<(&str, &str, &str)> = active_triples
        .iter()
        .map(|(b, ep, m)| (b.as_str(), ep.as_str(), m.as_str()))
        .collect();
    let base = catalog::recommend_for_hardware_with_endpoint_identity(
        &hw,
        "coding",
        &ollama_models,
        &[],
        &active_refs,
        &catalog_ollama_ep,
        "http://127.0.0.1:10100/inference/v1",
        has_qwen4_fable_files(),
    );
    let mut gems = crate::model_intel::search_hf_gguf(
        query,
        base.effective_vram_gb,
        base.usable_vram_gb,
        base.ram_gb,
        &ollama_models,
        &active_ollama_models,
    )
    .await;
    for gem in &mut gems {
        gem.target_endpoint = Some(catalog_ollama_ep.clone());
    }
    gems
}

/// Unified 1-click installer/activator for ANY catalog model (Ollama streaming pull, Magnitude Dual-Lane, OR auto llama-server CUDA + Qwen4 Fable-5 + PLE).
#[allow(dead_code)]
pub async fn install_or_activate_model(
    model_id: &str,
    cfg_lock: Arc<RwLock<EquinoxConfig>>,
    engine: LocalEngineManager,
    job: Arc<RwLock<InstallJobState>>,
    db: Db,
    tx: broadcast::Sender<String>,
) -> Result<InstallJobState> {
    install_or_activate_model_with_backend(model_id, None, None, cfg_lock, engine, job, db, tx).await
}

/// H-06: Component-aware, case-normalized path containment check rejecting sibling directories
/// (e.g. `qwen4-fable5-backup`) AND unrelated identically named directories outside `dir_root`!
pub(crate) fn is_path_inside_dir(candidate: &std::path::Path, dir_root: &std::path::Path) -> bool {
    let norm_comps = |p: &std::path::Path| -> Vec<String> {
        let mut out = Vec::new();
        for comp in p.components() {
            match comp {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    out.pop();
                }
                other => {
                    let s = other.as_os_str().to_string_lossy().replace('\\', "/");
                    let normalized = if cfg!(windows) {
                        s.to_ascii_lowercase()
                    } else {
                        s
                    };
                    if !normalized.is_empty() && normalized != "/" {
                        out.push(normalized);
                    }
                }
            }
        }
        out
    };
    let root_c = norm_comps(dir_root);
    let cand_c = norm_comps(candidate);
    !root_c.is_empty() && cand_c.len() >= root_c.len() && cand_c[..root_c.len()] == root_c[..]
}

/// C2-M11 + M-08 + M4: Publishes an instant config activation result WITHOUT overwriting an unrelated
/// actively running download job, gating publication on the activation generation committed at config
/// write time AND allocating monotonic `revision` STRICTLY INSIDE the job write lock so overlapping
/// instant activations can NEVER publish out of order!
async fn publish_instant_activation_result(
    job: &Arc<RwLock<InstallJobState>>,
    tx: &broadcast::Sender<String>,
    done: &mut InstallJobState,
    expected_activation_gen: u64,
) -> bool {
    let mut j = job.write().await;
    if current_activation_generation() != expected_activation_gen {
        // M4 + F-M03: A newer activation already committed configuration — drop stale discovery
        // result AND mark the caller's HTTP payload as `activation_superseded` so Studio suppresses
        // stale success toasts!
        done.instance_id = daemon_instance_id();
        done.outcome_code = Some("activation_superseded".to_string());
        done.step = "Substituído por ativação mais recente".to_string();
        done.message = String::new();
        return false;
    }
    done.instance_id = daemon_instance_id();
    if j.state != "running" {
        done.revision = next_install_revision();
        *j = done.clone();
        drop(j);
        crate::warm_cache::evict_prefix("setup");
        let _ = tx.send(json!({"type": "setup_updated", "data": done}).to_string());
        true
    } else {
        drop(j);
        crate::warm_cache::evict_prefix("setup");
        let _ = tx.send(
            json!({"type": "setup_updated", "data": {"activated_while_downloading": true}}).to_string(),
        );
        false
    }
}

/// M-10 + M-12 + C2-H06 + C2-M08 + C2-M11: Backend-qualified model installer/activator.
/// Resolves curated catalog specs FIRST (so Magnitude catalog IDs like `qwen3-coder-30b-a3b-magnitude`
/// map to their executable `source_ref` `qwen3-coder-30b-a3b`, and managed Qwen4 NEVER loses its
/// dedicated GGUF installer path!), honors shootout winner endpoints/lanes, and never clobbers an
/// active download job!
#[allow(clippy::too_many_arguments)]
pub async fn install_or_activate_model_with_backend(
    model_id: &str,
    backend_hint: Option<&str>,
    endpoint_hint: Option<&str>,
    cfg_lock: Arc<RwLock<EquinoxConfig>>,
    engine: LocalEngineManager,
    job: Arc<RwLock<InstallJobState>>,
    db: Db,
    tx: broadcast::Sender<String>,
) -> Result<InstallJobState> {
    let trimmed = model_id.trim();
    if trimmed.is_empty() || trimmed.len() > 180 {
        return Err(anyhow!("Identificador de modelo inválido: `{model_id}`."));
    }
    // C11-M01: Capture in-process activation generation AND persisted on-disk `config_revision`
    // BEFORE ANY asynchronous preflight (`/api/tags`, filesystem scan, or download reservation)
    // so an earlier activation can NEVER overwrite a newer PUT, dual-lane save, or CLI edit!
    let (entry_act_gen, entry_disk_rev) = {
        let guard = cfg_lock.read().await;
        (
            current_activation_generation(),
            guard.local_engine.config_revision,
        )
    };
    let norm_hint = backend_hint
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    // C2-H06 + M-06: Resolve catalog specs strictly WITHIN the requested backend so an LM Studio or
    // Custom winner sharing a Magnitude `source_ref` NEVER gets misrouted into the Magnitude branch!
    let catalog_spec = catalog::all_models().into_iter().find(|m| {
        let id_match = m.id.eq_ignore_ascii_case(trimmed) || m.source_ref.eq_ignore_ascii_case(trimmed);
        if !id_match {
            return false;
        }
        match norm_hint.as_deref() {
            Some("ollama") => m.install_method == "ollama",
            Some("magnitude") => m.install_method == "magnitude",
            Some("llama-server" | "llama_server_qwen4") => m.install_method == "llama_server_qwen4",
            Some(_) => false,
            None => true,
        }
    });

    // Determine if this request should route directly to Dual-Lane coder configuration:
    // - Catalog entry with `install_method == "magnitude"` (using `spec.source_ref`!)
    // - OR non-catalog explicit non-Ollama backend (`magnitude | lm-studio | llama-server | custom`)
    let is_qwen4_catalog = catalog_spec
        .as_ref()
        .map(|s| s.install_method == "llama_server_qwen4")
        .unwrap_or(false);
    let is_magnitude_catalog = catalog_spec
        .as_ref()
        .map(|s| s.install_method == "magnitude")
        .unwrap_or(false);
    let explicit_non_ollama = norm_hint
        .as_deref()
        .map(|b| matches!(b, "magnitude" | "lm-studio" | "llama-server" | "custom"))
        .unwrap_or(false);

    if is_magnitude_catalog || (!is_qwen4_catalog && explicit_non_ollama) {
        let bh = if is_magnitude_catalog {
            "magnitude".to_string()
        } else {
            norm_hint.clone().unwrap_or_else(|| "custom".to_string())
        };
        let runtime_model = catalog_spec
            .as_ref()
            .map(|s| s.source_ref.clone())
            .unwrap_or_else(|| trimmed.to_string());
        let display_name = catalog_spec
            .as_ref()
            .map(|s| s.name.clone())
            .unwrap_or_else(|| runtime_model.clone());
        let target_ep = raw_endpoint_opt(endpoint_hint)
            .map(str::to_string)
            .or_else(|| config::LocalEngineConfig::default_endpoint_for_backend(&bh).map(str::to_string));

        let (saved, eng_st, act_gen) = configure_dual_lane_with_gen(
            &cfg_lock,
            &engine,
            &tx,
            DualLaneConfigReq {
                primary_endpoint: None,
                primary_model: None,
                coder_model: Some(runtime_model.clone()),
                coder_endpoint: target_ep,
                coder_backend: Some(bh.clone()),
                clear_coder_lane: false,
                allow_remote_endpoint: false,
            },
        )
        .await?;
        let resolved_ep = saved.for_coder_role().endpoint;
        // C10-M03: Derive activation readiness STRICTLY from server-computed credential-matched
        // `coder_online` / `coder_model_present` (NEVER an endpoint-only scan of discovered_backends)!
        let online = eng_st.coder_online;
        let model_present = eng_st.coder_model_present;
        let (outcome_code, step, msg) = if bh == "magnitude" {
            if online && model_present {
                (
                    "magnitude_ready".to_string(),
                    "Faixa Coder Magnitude pronta!".to_string(),
                    // F-L02: Report verified config & model availability without asserting an unverified GPU-size VRAM policy!
                    format!(
                        "{display_name} (`{runtime_model}`) configurado e disponível na faixa Coder via Magnitude ({resolved_ep})."
                    ),
                )
            } else if online {
                // Real 1-click `magnitude models pull <modelId>` when Magnitude CLI is installed locally!
                if let Some(mag_bin) = LocalEngineManager::find_magnitude_bin().filter(|_| {
                    LocalEngineManager::is_default_magnitude_origin(&resolved_ep)
                        && !runtime_model.is_empty()
                        && !runtime_model.chars().any(|c| c.is_whitespace() || c.is_control())
                }) {
                    let pull_model = runtime_model.clone();
                    let pull_display = display_name.clone();
                    let pull_ep = resolved_ep.clone();
                    let (my_job_id, initial) = {
                        let mut cur = job.write().await;
                        if cur.state == "running" {
                            return Ok(cur.clone());
                        }
                        let jid = next_install_job_id();
                        let st = InstallJobState {
                            state: "running".to_string(),
                            percent: 8,
                            step: format!("Baixando {pull_display} via Magnitude…"),
                            message: format!("Puxando `{pull_model}` com placement automático VRAM/RAM/NVMe."),
                            job_id: jid,
                            instance_id: daemon_instance_id(),
                            revision: next_install_revision(),
                            outcome_code: None,
                            model_name: Some(pull_model.clone()),
                            backend: Some("magnitude".to_string()),
                        };
                        *cur = st.clone();
                        (jid, st)
                    };
                    let _ = tx.send(json!({"type": "setup_updated", "data": initial}).to_string());
                    let job_bg = job.clone();
                    let tx_bg = tx.clone();
                    tokio::spawn(async move {
                        let mut cmd = Command::new(&mag_bin);
                        cmd.args(["models", "pull", &pull_model])
                            .stdout(Stdio::piped())
                            .stderr(Stdio::piped());
                        match cmd.output().await {
                            Ok(out) if out.status.success() => {
                                bump_setup_revision();
                                crate::warm_cache::evict_prefix("models:");
                                crate::warm_cache::evict_prefix("topology");
                                crate::warm_cache::evict_local_engine_caches();
                                let done = InstallJobState {
                                    state: "done".to_string(),
                                    percent: 100,
                                    step: "Modelo Magnitude pronto!".to_string(),
                                    message: format!(
                                        "{pull_display} (`{pull_model}`) baixado e ativado na faixa Coder ({pull_ep})."
                                    ),
                                    job_id: my_job_id,
                                    instance_id: daemon_instance_id(),
                                    revision: next_install_revision(),
                                    outcome_code: Some("magnitude_ready".to_string()),
                                    model_name: Some(pull_model),
                                    backend: Some("magnitude".to_string()),
                                };
                                let _ = set_job_done_owned(&job_bg, &tx_bg, my_job_id, None, done).await;
                            }
                            Ok(out) => {
                                let err_txt = String::from_utf8_lossy(&out.stderr);
                                let out_txt = String::from_utf8_lossy(&out.stdout);
                                let detail = if !err_txt.trim().is_empty() {
                                    err_txt.trim()
                                } else {
                                    out_txt.trim()
                                };
                                let short: String = detail.chars().take(240).collect();
                                set_job_error_owned(
                                    &job_bg,
                                    &tx_bg,
                                    my_job_id,
                                    format!("Magnitude não conseguiu baixar `{pull_model}`: {short}"),
                                )
                                .await;
                            }
                            Err(e) => {
                                set_job_error_owned(
                                    &job_bg,
                                    &tx_bg,
                                    my_job_id,
                                    format!("Erro ao executar `magnitude models pull`: {e}"),
                                )
                                .await;
                            }
                        }
                    });
                    return Ok(initial);
                }
                (
                    "magnitude_model_missing".to_string(),
                    "Configurado (modelo pendente no Magnitude)".to_string(),
                    format!(
                        "Magnitude online em {resolved_ep}, mas `{runtime_model}` não consta em /models. Rode `magnitude pull {runtime_model}`."
                    ),
                )
            } else {
                (
                    "magnitude_offline".to_string(),
                    "Configurado (Magnitude offline)".to_string(),
                    format!(
                        "{display_name} (`{runtime_model}`) salvo na faixa Coder ({resolved_ep}), mas o daemon Magnitude está offline. Inicie com `magnitude serve` e garanta `magnitude pull {runtime_model}`."
                    ),
                )
            }
        } else if online && model_present {
            (
                "coder_ready".to_string(),
                format!("Faixa Coder ({bh}) pronta!"),
                format!("{display_name} ativado na faixa Coder via {bh} ({resolved_ep})."),
            )
        } else {
            (
                "coder_configured".to_string(),
                format!("Faixa Coder ({bh}) configurada"),
                format!("{display_name} salvo na faixa Coder via {bh} ({resolved_ep}). Verifique se o servidor local está online com o modelo carregado."),
            )
        };
        let mut done = InstallJobState {
            state: "done".to_string(),
            percent: 100,
            step,
            message: msg,
            job_id: 0,
            instance_id: daemon_instance_id(),
            revision: 0,
            outcome_code: Some(outcome_code),
            model_name: Some(runtime_model.clone()),
            backend: Some(bh.clone()),
        };
        let _ = publish_instant_activation_result(&job, &tx, &mut done, act_gen).await;
        let _ = db.log_event(
            "engine",
            "local",
            &format!("Faixa Coder ({bh}): {runtime_model}"),
            &resolved_ep,
            0,
            0,
        );
        return Ok(done);
    }

    // C12-M13: Handle managed Qwen4 (`llama_server_qwen4`) BEFORE Ollama-specific endpoint
    // validation so canonical `:8080/v1` or omitted endpoint succeeds while custom ports/controls fail!
    if is_qwen4_catalog {
        validate_managed_qwen4_endpoint_hint(endpoint_hint, "Instalação/ativação")?;
        if has_qwen4_fable_files() {
            let cfg_snap = cfg_lock.read().await.clone();
            if let Some(llama_bin) = find_llama_server_bin(&cfg_snap) {
                let models_dir = EquinoxConfig::home_dir().join("models").join("qwen4-fable5");
                let mut model_gguf: Option<String> = None;
                let mut ple_gguf: Option<String> = None;
                for e in walkdir::WalkDir::new(&models_dir).into_iter().flatten() {
                    let p = e.path();
                    if p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("gguf") {
                        let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
                        if name.contains("engram") || name.contains("ple") {
                            ple_gguf = Some(p.to_string_lossy().replace('\\', "/"));
                        } else {
                            model_gguf = Some(p.to_string_lossy().replace('\\', "/"));
                        }
                    }
                }
                if let Some(mpath) = model_gguf {
                    let committed_gen = {
                        let mut cfg = cfg_lock.write().await;
                        commit_local_engine_mutation_if_unmodified(
                            &mut cfg,
                            entry_act_gen,
                            entry_disk_rev,
                            |c| {
                                c.local_engine.set_primary_endpoint(
                                    "http://127.0.0.1:8080/v1".to_string(),
                                    Some("managed_llama_server"),
                                );
                                c.local_engine.model = "Qwen4-35B-A3B-Fable-5-Coding-Distilled".to_string();
                                c.local_engine.llama_server_bin =
                                    Some(llama_bin.to_string_lossy().replace('\\', "/"));
                                c.local_engine.model_path = Some(mpath);
                                c.local_engine.ple_path = ple_gguf;
                                c.local_engine.gpu_layers = -1;
                                c.local_engine.lazy_mode = "on".to_string();
                                c.local_engine.extra_args = vec![];
                                Ok(())
                            },
                        )?
                        .map(|(_, g)| g)
                    };
                    let Some(act_gen) = committed_gen else {
                        crate::warm_cache::evict_local_engine_caches();
                        return Ok(InstallJobState {
                            state: "done".to_string(),
                            percent: 100,
                            step: "Ativação substituída".to_string(),
                            message: "Uma configuração mais recente já foi salva; a ativação anterior não sobrescreveu seu motor ativo.".to_string(),
                            job_id: 0,
                            instance_id: daemon_instance_id(),
                            revision: 0,
                            outcome_code: Some("activation_superseded".to_string()),
                            model_name: Some("Qwen4-35B Coding (Fable-5)".to_string()),
                            backend: Some("llama-server".to_string()),
                        });
                    };
                    crate::warm_cache::evict_local_engine_caches();
                    let mut done = InstallJobState {
                        state: "done".to_string(),
                        percent: 100,
                        step: "Configurado!".to_string(),
                        message: "Qwen4-35B Coding (Fable-5) agora é sua IA local ativa (carrega sob demanda no motor local).".to_string(),
                        job_id: 0,
                        instance_id: daemon_instance_id(),
                        revision: 0,
                        outcome_code: Some("qwen4_configured".to_string()),
                        model_name: Some("Qwen4-35B Coding (Fable-5)".to_string()),
                        backend: Some("llama-server".to_string()),
                    };
                    let _ = publish_instant_activation_result(&job, &tx, &mut done, act_gen).await;
                    let _ = db.log_event("engine", "local", "Modelo ativo: Qwen4-35B Coding (Fable-5)", "llama-server", 0, 0);
                    return Ok(done);
                }
            }
        }
        return start_qwen4_install_with_baseline(
            cfg_lock,
            engine,
            job,
            db,
            tx,
            Some((entry_act_gen, entry_disk_rev)),
        )
        .await;
    }

    // Validate optional explicit Ollama endpoint override (`C2-M08` + `M-06` + `H5` + `F-H02` + `C12-L01`, strictly loopback!)
    // When `endpoint_hint` is omitted, preserve the exact configured loopback Ollama endpoint rather than
    // silently reverting to hardcoded IPv4 `:11434/v1`!
    let target_ollama_ep = match raw_endpoint_opt(endpoint_hint) {
        Some(ep) => {
            let norm = validate_local_http_endpoint(ep, true)?;
            validate_backend_endpoint_consistency("ollama", &norm)?;
            norm
        }
        None => {
            let cfg_snap = cfg_lock.read().await.clone();
            resolve_configured_ollama_endpoint(&cfg_snap.local_engine)
        }
    };
    let target_ollama_origin =
        config::LocalEngineConfig::ollama_native_api_base_from_endpoint(&target_ollama_ep)
            .unwrap_or_else(|| "http://127.0.0.1:11434".to_string());
    let is_default_ollama_origin = is_default_ollama_installation_origin(&target_ollama_origin);
    let should_reconcile_coder_to_ollama = norm_hint.as_deref() == Some("ollama");

    // M7 + F-M06: Probe LIVE HTTP inventory with typed outcomes (`Ready` / `ConfirmedOffline` / `Error`)
    // at the exact selected `target_ollama_origin` FIRST so HTTP 401/500/parse errors NEVER trigger
    // `ollama serve` or manifest fallback, and live IPv6/custom servers never require local CLI!
    let resolve_live_ollama_inventory = |origin: String, is_default: bool| async move {
        match detect_ollama_models_probe(&origin).await {
            OllamaTagsProbe::Ready(live) => Ok(live),
            OllamaTagsProbe::Error(e) => Err(anyhow!(
                "Erro ao consultar inventário Ollama em `{origin}/api/tags`: {e}"
            )),
            OllamaTagsProbe::ConfirmedOffline if is_default => {
                let bin = which_binary("ollama").ok_or_else(|| {
                    anyhow!("Ollama não está instalado neste PC. Instale em ollama.com ou escolha Qwen4 via llama-server.")
                })?;
                ensure_ollama_running_at(&bin, &origin).await?;
                detect_ollama_models_live_http(&origin)
                    .await
                    .map_err(|e| anyhow!("Ollama ({origin}) não respondeu em /api/tags após inicialização: {e}"))
            }
            OllamaTagsProbe::ConfirmedOffline => Err(anyhow!(
                "Servidor Ollama selecionado ({origin}) está offline (conexão recusada em /api/tags)."
            )),
        }
    };

    let spec = if let Some(found) = catalog_spec {
        found
    } else {
        let safe_ref = !trimmed.chars().any(|c| c.is_whitespace() || matches!(c, ';' | '&' | '|' | '$' | '`'));
        if !safe_ref {
            return Err(anyhow!("Identificador de modelo inválido: `{model_id}`."));
        }
        let existing = resolve_live_ollama_inventory(
            target_ollama_origin.clone(),
            is_default_ollama_origin,
        )
        .await?;
        let matched_opt = resolve_installed_ollama_tag_for_activation(&existing, trimmed)?;
        if let Some(matched) = matched_opt.as_ref() {
            // C11-M01: Verify activation baseline BEFORE unloading managed or mutating config!
            let committed_gen = {
                let mut cfg = cfg_lock.write().await;
                commit_local_engine_mutation_if_unmodified(
                    &mut cfg,
                    entry_act_gen,
                    entry_disk_rev,
                    |c| {
                        // C2-H01 + C2-M08 + M-06: Identity-safe setter persisting explicit `ollama` primary_backend!
                        c.local_engine.set_primary_endpoint_with_backend(
                            target_ollama_ep.clone(),
                            Some("auto"),
                            Some("ollama"),
                        );
                        c.local_engine.model = matched.clone();
                        if should_reconcile_coder_to_ollama {
                            c.local_engine.clear_coder_lane();
                        }
                        Ok(())
                    },
                )?
                .map(|(_, g)| g)
            };
            let Some(act_gen) = committed_gen else {
                crate::warm_cache::evict_local_engine_caches();
                return Ok(InstallJobState {
                    state: "done".to_string(),
                    percent: 100,
                    step: "Ativação substituída".to_string(),
                    message: "Uma configuração mais recente já foi salva; a ativação anterior não sobrescreveu seu motor ativo.".to_string(),
                    job_id: 0,
                    instance_id: daemon_instance_id(),
                    revision: 0,
                    outcome_code: Some("activation_superseded".to_string()),
                    model_name: Some(matched.clone()),
                    backend: Some("ollama".to_string()),
                });
            };
            let _ = engine.unload_managed().await;
            crate::warm_cache::evict_local_engine_caches();
            let mut done = InstallJobState {
                state: "done".to_string(),
                percent: 100,
                step: "Ativado!".to_string(),
                message: format!("{matched} agora é sua IA local ativa (via Ollama em {target_ollama_ep})."),
                job_id: 0,
                instance_id: daemon_instance_id(),
                revision: 0,
                outcome_code: Some("ollama_activated".to_string()),
                model_name: Some(matched.clone()),
                backend: Some("ollama".to_string()),
            };
            let _ = publish_instant_activation_result(&job, &tx, &mut done, act_gen).await;
            let _ = db.log_event("engine", "local", &format!("Modelo ativo: {matched}"), &target_ollama_ep, 0, 0);
            return Ok(done);
        }

        // Allow 1-click pull of ANY Hugging Face GGUF (`hf.co/owner/repo`) or custom Ollama tag!
        let pretty = trimmed
            .trim_start_matches("hf.co/")
            .split('/')
            .next_back()
            .unwrap_or(trimmed)
            .to_string();
        catalog::ModelSpec {
            id: trimmed.to_string(),
            name: pretty,
            family: if trimmed.starts_with("hf.co/") { "Hugging Face".into() } else { "Ollama".into() },
            architecture: "GGUF".into(),
            params_label: "Custom".into(),
            context_k: 64,
            license: "Open".into(),
            tier: "hidden_gem".into(),
            tagline: "Modelo comunitário via Ollama".into(),
            reason: String::new(),
            tradeoff: String::new(),
            install_method: "ollama".into(),
            source_ref: trimmed.to_string(),
            hf_repo: trimmed.strip_prefix("hf.co/").map(String::from),
            size_gb: 8.0,
            kv_cache_gb: 2.0,
            min_vram_gb: 8.0,
            ideal_vram_gb: 12.0,
            min_ram_gb: 16.0,
            best_for: vec!["gems".into()],
            speed_hint: String::new(),
            highlights: vec![],
            code_score: 75,
            agent_score: 70,
            reasoning_score: 75,
            tool_score: 75,
            benchmarks: vec![],
        }
    };

    // Ollama model path (`M-06` + `M7` + `C14-M06`: deterministic exact -> `:latest` -> sole prefix match;
    // reject ambiguous multi-tag references instead of activating an inventory-order-dependent tag!)
    let existing = resolve_live_ollama_inventory(
        target_ollama_origin.clone(),
        is_default_ollama_origin,
    )
    .await?;
    let matched_opt = resolve_installed_ollama_tag_for_activation(&existing, &spec.source_ref)?;
    if let Some(matched) = matched_opt.as_ref() {
        let committed_gen = {
            let mut cfg = cfg_lock.write().await;
            commit_local_engine_mutation_if_unmodified(
                &mut cfg,
                entry_act_gen,
                entry_disk_rev,
                |c| {
                    // C2-H01 + C2-M08 + M-06: Identity-safe setter persisting explicit `ollama` primary_backend!
                    c.local_engine.set_primary_endpoint_with_backend(
                        target_ollama_ep.clone(),
                        Some("auto"),
                        Some("ollama"),
                    );
                    c.local_engine.model = matched.clone();
                    if should_reconcile_coder_to_ollama {
                        c.local_engine.clear_coder_lane();
                    }
                    Ok(())
                },
            )?
            .map(|(_, g)| g)
        };
        let Some(act_gen) = committed_gen else {
            crate::warm_cache::evict_local_engine_caches();
            return Ok(InstallJobState {
                state: "done".to_string(),
                percent: 100,
                step: "Ativação substituída".to_string(),
                message: "Uma configuração mais recente já foi salva; a ativação anterior não sobrescreveu seu motor ativo.".to_string(),
                job_id: 0,
                instance_id: daemon_instance_id(),
                revision: 0,
                outcome_code: Some("activation_superseded".to_string()),
                model_name: Some(spec.name.clone()),
                backend: Some("ollama".to_string()),
            });
        };
        crate::warm_cache::evict_local_engine_caches();
        let mut done = InstallJobState {
            state: "done".to_string(),
            percent: 100,
            step: "Ativado!".to_string(),
            message: format!("{} já estava baixado e agora é sua IA local ativa.", spec.name),
            job_id: 0,
            instance_id: daemon_instance_id(),
            revision: 0,
            outcome_code: Some("ollama_activated".to_string()),
            model_name: Some(spec.name.clone()),
            backend: Some("ollama".to_string()),
        };
        let _ = publish_instant_activation_result(&job, &tx, &mut done, act_gen).await;
        let _ = db.log_event("engine", "local", &format!("Modelo ativo: {}", spec.name), matched, 0, 0);
        return Ok(done);
    }

    // C2-M11 + M-09 + M4 + F-M03 + C11-M01: Reserve installation state and carry the PRE-PREFLIGHT
    // `(entry_act_gen, entry_disk_rev)` baseline captured before `/api/tags`, so ANY PUT, dual-lane
    // save, or independent CLI write that occurred during async inventory discovery ALSO supersedes
    // this download's activation commit!
    let reserved_act_gen = entry_act_gen;
    let reserved_disk_rev = entry_disk_rev;
    let (my_job_id, initial) = {
        let mut cur = job.write().await;
        if cur.state == "running" {
            return Ok(cur.clone());
        }
        let jid = next_install_job_id();
        let st = InstallJobState {
            state: "running".to_string(),
            percent: 2,
            step: format!("Iniciando download de {}…", spec.name),
            message: format!("Baixando via Ollama (~{:.0} GB). Você pode continuar usando o app.", spec.size_gb),
            job_id: jid,
            instance_id: daemon_instance_id(),
            revision: next_install_revision(),
            outcome_code: None,
            model_name: Some(spec.name.clone()),
            backend: Some("ollama".to_string()),
        };
        *cur = st.clone();
        (jid, st)
    };
    let _ = tx.send(json!({"type": "setup_updated", "data": initial}).to_string());

    tokio::spawn(async move {
        const MAX_PULL_FRAME_BYTES: usize = 64 * 1024;
        const PULL_CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap();
        let pull_url = format!("{}/api/pull", target_ollama_origin.trim_end_matches('/'));
        // M-10: Bound initial response header wait with `PULL_CHUNK_IDLE_TIMEOUT` so a server
        // stalling before headers never hangs the install job indefinitely!
        let send_res = tokio::time::timeout(
            PULL_CHUNK_IDLE_TIMEOUT,
            client
                .post(&pull_url)
                .json(&json!({ "name": spec.source_ref, "stream": true }))
                .send(),
        )
        .await;
        let mut resp = match send_res {
            Ok(Ok(r)) if r.status().is_success() => r,
            Ok(Ok(r)) => {
                set_job_error_owned(&job, &tx, my_job_id, format!("Ollama recusou o download (HTTP {}).", r.status())).await;
                return;
            }
            Ok(Err(e)) => {
                set_job_error_owned(&job, &tx, my_job_id, format!("Falha ao conectar no Ollama ({pull_url}): {e}")).await;
                return;
            }
            Err(_) => {
                set_job_error_owned(
                    &job,
                    &tx,
                    my_job_id,
                    "Timeout aguardando resposta inicial (headers) do Ollama (>120s).".to_string(),
                )
                .await;
                return;
            }
        };

        let mut buf: Vec<u8> = Vec::new();
        let mut last_emit = Instant::now();
        let mut last_frame_status: Option<String> = None;
        let mut saw_terminal_success = false;

        // M-10 + L3: Strict raw-byte NDJSON framing — bounded header + chunk inactivity timeout,
        // strict 64 KiB byte cap checked BEFORE decoding, strict UTF-8 validation ONCE per complete
        // frame (preserving split multibyte UTF-8 across chunks while rejecting invalid bytes!),
        // structural validation of EVERY non-empty frame, AND strict finality of `status == "success"`!
        loop {
            match tokio::time::timeout(PULL_CHUNK_IDLE_TIMEOUT, resp.chunk()).await {
                Ok(Ok(Some(bytes))) => {
                    if !bytes.contains(&b'\n') && buf.len().saturating_add(bytes.len()) > MAX_PULL_FRAME_BYTES {
                        set_job_error_owned(
                            &job,
                            &tx,
                            my_job_id,
                            "Resposta NDJSON do Ollama excedeu limite de tamanho de frame (64 KiB).".to_string(),
                        )
                        .await;
                        return;
                    }
                    buf.extend_from_slice(&bytes);
                    while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                        if nl > MAX_PULL_FRAME_BYTES {
                            set_job_error_owned(
                                &job,
                                &tx,
                                my_job_id,
                                "Frame NDJSON do Ollama excedeu 64 KiB.".to_string(),
                            )
                            .await;
                            return;
                        }
                        let raw_line: Vec<u8> = buf.drain(..=nl).collect();
                        let line_bytes = raw_line[..nl].strip_suffix(b"\r").unwrap_or(&raw_line[..nl]);
                        let line_str = match std::str::from_utf8(line_bytes) {
                            Ok(s) => s.trim(),
                            Err(e) => {
                                set_job_error_owned(
                                    &job,
                                    &tx,
                                    my_job_id,
                                    format!("Frame NDJSON do Ollama contém UTF-8 inválido: {e}"),
                                )
                                .await;
                                return;
                            }
                        };
                        if line_str.is_empty() {
                            continue;
                        }
                        if saw_terminal_success {
                            set_job_error_owned(
                                &job,
                                &tx,
                                my_job_id,
                                "Stream NDJSON do Ollama continuou após frame terminal `success` — ativação cancelada."
                                    .to_string(),
                            )
                            .await;
                            return;
                        }
                        let frame = match parse_ollama_pull_frame(line_str) {
                            Ok(f) => f,
                            Err(e) => {
                                set_job_error_owned(&job, &tx, my_job_id, e.to_string()).await;
                                return;
                            }
                        };
                        if frame.status == "success" {
                            saw_terminal_success = true;
                        }
                        last_frame_status = Some(frame.status.clone());
                        let pct = if frame.total > 0 {
                            ((frame.completed as f64 / frame.total as f64) * 95.0).clamp(3.0, 96.0) as u8
                        } else if frame.status == "success" {
                            99
                        } else {
                            5
                        };
                        if last_emit.elapsed() > Duration::from_millis(650) || frame.status == "success" {
                            last_emit = Instant::now();
                            let msg = if frame.total > 0 {
                                format!(
                                    "{:.1} GB de {:.1} GB — {}",
                                    frame.completed as f64 / 1e9,
                                    frame.total as f64 / 1e9,
                                    frame.status
                                )
                            } else {
                                frame.status.clone()
                            };
                            set_job_progress_owned(&job, &tx, my_job_id, pct, &format!("Baixando {}…", spec.name), &msg).await;
                        }
                    }
                    // M-10: Enforce 64 KiB cap on remaining buffered tail AFTER draining complete lines!
                    if buf.len() > MAX_PULL_FRAME_BYTES {
                        set_job_error_owned(
                            &job,
                            &tx,
                            my_job_id,
                            "Resposta NDJSON do Ollama excedeu limite de tamanho de frame (64 KiB).".to_string(),
                        )
                        .await;
                        return;
                    }
                }
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    set_job_error_owned(
                        &job,
                        &tx,
                        my_job_id,
                        format!("Download do Ollama interrompido durante a transferência: {e}"),
                    )
                    .await;
                    return;
                }
                Err(_) => {
                    set_job_error_owned(
                        &job,
                        &tx,
                        my_job_id,
                        "Timeout por inatividade (>120s) durante o download do Ollama.".to_string(),
                    )
                    .await;
                    return;
                }
            }
        }
        if buf.len() > MAX_PULL_FRAME_BYTES {
            set_job_error_owned(
                &job,
                &tx,
                my_job_id,
                "Frame final NDJSON do Ollama excedeu limite de 64 KiB.".to_string(),
            )
            .await;
            return;
        }
        let trailing_str = match std::str::from_utf8(&buf) {
            Ok(s) => s.trim(),
            Err(e) => {
                set_job_error_owned(
                    &job,
                    &tx,
                    my_job_id,
                    format!("Frame final NDJSON do Ollama contém UTF-8 inválido: {e}"),
                )
                .await;
                return;
            }
        };
        if !trailing_str.is_empty() {
            if saw_terminal_success {
                set_job_error_owned(
                    &job,
                    &tx,
                    my_job_id,
                    "Stream NDJSON do Ollama continuou após frame terminal `success` — ativação cancelada."
                        .to_string(),
                )
                .await;
                return;
            }
            match parse_ollama_pull_frame(trailing_str) {
                Ok(frame) => {
                    if frame.status == "success" {
                        saw_terminal_success = true;
                    }
                    last_frame_status = Some(frame.status);
                }
                Err(e) => {
                    set_job_error_owned(&job, &tx, my_job_id, e.to_string()).await;
                    return;
                }
            }
        }
        if !saw_terminal_success || last_frame_status.as_deref() != Some("success") {
            set_job_error_owned(
                &job,
                &tx,
                my_job_id,
                format!(
                    "Download de {} não encerrou com frame terminal `success` (último status: {:?}) — ativação cancelada.",
                    spec.name,
                    last_frame_status.as_deref().unwrap_or("nenhum")
                ),
            )
            .await;
            return;
        }

        // M-10 + M-06 + N-M05: Require a live HTTP `/api/tags` confirmation from the EXACT
        // `target_ollama_origin` (NEVER falling back to local default filesystem manifests!)!
        let post_pull_models = match detect_ollama_models_live_http(&target_ollama_origin).await {
            Ok(models) => models,
            Err(e) => {
                set_job_error_owned(
                    &job,
                    &tx,
                    my_job_id,
                    format!(
                        "Falha ao confirmar download de {} ao vivo em {target_ollama_origin}/api/tags ({e}) — ativação cancelada.",
                        spec.source_ref
                    ),
                )
                .await;
                return;
            }
        };
        let verified_tag = post_pull_models
            .iter()
            .find(|im| {
                im.eq_ignore_ascii_case(&spec.source_ref)
                    || (!spec.source_ref.contains(':')
                        && im.eq_ignore_ascii_case(&format!("{}:latest", spec.source_ref)))
            })
            .cloned();
        let Some(final_model_tag) = verified_tag else {
            set_job_error_owned(
                &job,
                &tx,
                my_job_id,
                format!(
                    "Download de {} não foi confirmado em {target_ollama_origin}/api/tags — ativação cancelada.",
                    spec.source_ref
                ),
            )
            .await;
            return;
        };

        // Activate freshly pulled model on the EXACT winning origin ONLY IF no newer in-process
        // activation OR external CLI write committed since entry preflight (`M-06` + `F-M03` + `C11-M01`)!
        let act_gen = {
            let mut cfg = cfg_lock.write().await;
            match commit_local_engine_mutation_if_unmodified(
                &mut cfg,
                reserved_act_gen,
                reserved_disk_rev,
                |c| {
                    c.local_engine.set_primary_endpoint_with_backend(
                        target_ollama_ep.clone(),
                        Some("auto"),
                        Some("ollama"),
                    );
                    c.local_engine.model = final_model_tag.clone();
                    if should_reconcile_coder_to_ollama {
                        c.local_engine.clear_coder_lane();
                    }
                    Ok(())
                },
            ) {
                Ok(Some((_, g))) => g,
                Ok(None) => {
                    drop(cfg);
                    mark_job_superseded_owned(&job, &tx, my_job_id).await;
                    crate::warm_cache::evict_local_engine_caches();
                    let _ = db.log_event(
                        "engine",
                        "local",
                        &format!("{} baixado (ativação preservada)", spec.name),
                        &final_model_tag,
                        0,
                        0,
                    );
                    return;
                }
                Err(e) => {
                    drop(cfg);
                    set_job_error_owned(
                        &job,
                        &tx,
                        my_job_id,
                        format!(
                            "{} foi baixado, mas falhou ao persistir a ativação em config.toml: {e}",
                            spec.name
                        ),
                    )
                    .await;
                    let _ = db.log_event(
                        "engine",
                        "local",
                        &format!("Falha ao ativar {}", spec.name),
                        &format!("{e}"),
                        0,
                        0,
                    );
                    return;
                }
            }
        };
        let cfg_now = cfg_lock.read().await.clone();
        let _ = engine.status(&cfg_now.local_engine).await;

        let done = InstallJobState {
            state: "done".to_string(),
            percent: 100,
            step: "Pronto!".to_string(),
            message: format!("{} instalado e ativado como sua IA local gratuita!", spec.name),
            job_id: my_job_id,
            instance_id: daemon_instance_id(),
            revision: 0,
            outcome_code: Some("ollama_downloaded".to_string()),
            model_name: Some(spec.name.clone()),
            backend: Some("ollama".to_string()),
        };
        let published = set_job_done_owned(&job, &tx, my_job_id, Some(act_gen), done).await;
        crate::warm_cache::evict_local_engine_caches();
        let _ = db.log_event("engine", "local", &format!("{} instalado e ativo", spec.name), &final_model_tag, 0, 0);
        if published {
            notify::send_desktop_notification(
                "Equinox — IA Local pronta!",
                &format!("{} instalado e pronto para uso gratuito.", spec.name),
            );
        }
    });

    Ok(initial)
}

struct OllamaPullFrame {
    status: String,
    total: u64,
    completed: u64,
}

/// M-10: Strict per-frame NDJSON validator for Ollama `/api/pull`.
/// Rejects malformed JSON, non-object frames, `"error"` frames, AND statusless `{}` frames so
/// an empty or nonterminal trailing frame can NEVER preserve an earlier `"status": "success"`!
fn parse_ollama_pull_frame(line: &str) -> Result<OllamaPullFrame> {
    let v: Value = serde_json::from_str(line)
        .map_err(|e| anyhow!("Frame JSON inválido durante download do Ollama: {e}"))?;
    let obj = v.as_object().ok_or_else(|| {
        anyhow!("Frame NDJSON inválido durante download do Ollama (esperado objeto JSON).")
    })?;
    if let Some(err_val) = obj.get("error") {
        if !err_val.is_null() {
            let err_text = err_val
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| err_val.to_string());
            return Err(anyhow!("Erro no Ollama: {err_text}"));
        }
    }
    let status = obj
        .get("status")
        .and_then(|s| s.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow!("Frame NDJSON do Ollama sem campo `status` válido — download abortado.")
        })?
        .to_string();
    let total = obj.get("total").and_then(|n| n.as_u64()).unwrap_or(0);
    let completed = obj.get("completed").and_then(|n| n.as_u64()).unwrap_or(0);
    Ok(OllamaPullFrame {
        status,
        total,
        completed,
    })
}

/// H-01 + C12-M03: Credential-safe Magnitude discovery probe used during onboarding (`--local-engine magnitude`).
/// Uses the origin-aware `set_coder_endpoint` setter, strips unrelated primary credentials, AND
/// resolves the discovered backend STRICTLY via credential-qualified `find_backend_for_lane` so a
/// succeeding primary or anonymous probe NEVER masks an unauthorized coder credential!
pub(crate) async fn probe_magnitude_for_onboarding(
    base_cfg: &config::LocalEngineConfig,
    magnitude_endpoint: &str,
) -> Option<crate::llm::DiscoveredBackend> {
    let mut probe_cfg = base_cfg.clone();
    probe_cfg.set_coder_endpoint(
        Some(magnitude_endpoint.to_string()),
        Some("magnitude".to_string()),
    );
    let mag_id = config::LocalEngineConfig::canonical_endpoint_identity(magnitude_endpoint);
    if config::LocalEngineConfig::canonical_endpoint_identity(&probe_cfg.endpoint) != mag_id {
        probe_cfg.api_key = None;
    }
    let coder_lane = probe_cfg.for_coder_role();
    let engine_probe = LocalEngineManager::new(&probe_cfg);
    let backends = engine_probe.probe_backends_loopback(&probe_cfg).await;
    LocalEngineManager::find_backend_for_lane(&backends, &coder_lane, true)
        .filter(|b| b.online)
        .cloned()
}

/// H-06: Reconciles primary + coder config after removing managed Qwen4 files under `models_dir`,
/// clearing the coder lane ONLY when it actually targeted the removed managed installation (NEVER
/// erasing an independent `llama-server` on another port or its `coder_api_key`)!
pub(crate) fn reconcile_managed_qwen4_uninstall_config(
    le: &mut config::LocalEngineConfig,
    models_dir: &std::path::Path,
    unloaded_managed_ep: Option<&str>,
) -> bool {
    let model_path_matches = le
        .model_path
        .as_deref()
        .map(|p| is_path_inside_dir(std::path::Path::new(p), models_dir))
        .unwrap_or(false);
    let ple_path_matches = le
        .ple_path
        .as_deref()
        .map(|p| is_path_inside_dir(std::path::Path::new(p), models_dir))
        .unwrap_or(false);
    let primary_id_before = config::LocalEngineConfig::canonical_endpoint_identity(&le.endpoint);
    let unloaded_id = unloaded_managed_ep.and_then(config::LocalEngineConfig::canonical_endpoint_identity);
    let coder_id_before = le.effective_coder_identity();
    let coder_inherits_primary = le.coder_endpoint.is_none() && le.coder_backend.is_none();

    let primary_is_managed_qwen4 = le.mode == "managed_llama_server"
        && (model_path_matches
            || (le.model_path.is_none()
                && (le.model.eq_ignore_ascii_case("Qwen4-35B-A3B-Fable-5-Coding-Distilled")
                    || le.model.eq_ignore_ascii_case("qwen4-fable5"))));
    if model_path_matches {
        le.model_path = None;
    }
    if ple_path_matches {
        le.ple_path = None;
    }
    if primary_is_managed_qwen4 {
        le.set_primary_endpoint_with_backend(
            "http://127.0.0.1:11434/v1".to_string(),
            Some("auto"),
            Some("ollama"),
        );
        le.model.clear();
    }
    let coder_is_qwen4_name = le
        .coder_model
        .as_deref()
        .map(|m| {
            m.eq_ignore_ascii_case("Qwen4-35B-A3B-Fable-5-Coding-Distilled")
                || m.eq_ignore_ascii_case("qwen4-fable5")
        })
        .unwrap_or(false);
    let coder_targets_unloaded_managed =
        unloaded_id.is_some() && coder_id_before == unloaded_id;
    let coder_targets_removed_primary = primary_is_managed_qwen4
        && (coder_inherits_primary
            || (primary_id_before.is_some() && coder_id_before == primary_id_before));
    if coder_is_qwen4_name && (coder_targets_unloaded_managed || coder_targets_removed_primary) {
        le.clear_coder_lane();
    }
    primary_is_managed_qwen4
}

/// Permanently removes an installed local model (Ollama model or managed Qwen4 Fable-5 folder)
/// to reclaim SSD space, unloading it first if active and safely switching to another installed model.
#[allow(dead_code)]
pub async fn uninstall_model(
    model_id: &str,
    cfg_lock: Arc<RwLock<EquinoxConfig>>,
    engine: LocalEngineManager,
    db: Db,
    tx: broadcast::Sender<String>,
) -> Result<Value> {
    uninstall_model_with_backend(model_id, None, None, cfg_lock, engine, db, tx).await
}

/// C2-H07: Exhaustive allowlist of uninstallable backends — rejects Magnitude, LM Studio,
/// custom, and any unknown backend string BEFORE any destructive operation!
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UninstallTargetBackend {
    Auto,
    Ollama,
    ManagedQwen4,
}

fn parse_uninstall_backend_hint(backend_hint: Option<&str>) -> Result<UninstallTargetBackend> {
    let norm = backend_hint
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    match norm.as_deref() {
        None => Ok(UninstallTargetBackend::Auto),
        Some("ollama") => Ok(UninstallTargetBackend::Ollama),
        Some("llama-server" | "llama_server_qwen4") => Ok(UninstallTargetBackend::ManagedQwen4),
        Some("magnitude") => Err(anyhow!(
            "Remoção de disco para modelos Magnitude não é gerenciada pelo Ollama. Remova manualmente via CLI do Magnitude ou limpe a faixa Coder em Ajustes."
        )),
        Some(other) => Err(anyhow!(
            "Backend `{other}` não suportado para remoção de disco pelo Equinox (permitidos: `ollama`, `llama_server_qwen4`)."
        )),
    }
}

/// C15-M06: Shared exact-tag Ollama resolver used by BOTH catalog & non-catalog activation paths
/// (including HF Radar `hf.co/...` references). Rejects ambiguous multi-tag prefixes instead of
/// activating an inventory-order-dependent variant!
fn resolve_installed_ollama_tag_for_activation(
    existing: &[String],
    want: &str,
) -> Result<Option<String>> {
    let trimmed = want.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.contains(':') {
        return Ok(existing
            .iter()
            .find(|im| im.eq_ignore_ascii_case(trimmed))
            .cloned());
    }
    if let Some(exact) = crate::catalog::resolve_catalog_installed_ollama_tag(existing, trimmed) {
        return Ok(Some(exact));
    }
    let pref = format!("{}:", trimmed.to_ascii_lowercase());
    let amb: Vec<&str> = existing
        .iter()
        .filter(|im| im.to_ascii_lowercase().starts_with(&pref))
        .map(String::as_str)
        .collect();
    if amb.len() > 1 {
        return Err(anyhow!(
            "Referência ambígua `{trimmed}` corresponde a múltiplos modelos Ollama [{}]. Informe a tag exata para ativar.",
            amb.join(", ")
        ));
    }
    Ok(None)
}

/// C2-H07: Exact unambiguous Ollama model tag resolution before destructive disk removal.
/// Rejects nonexistent targets AND ambiguous multi-tag prefixes instead of deleting blindly!
fn resolve_exact_ollama_uninstall_tag(
    existing: &[String],
    trimmed: &str,
    target_ref: &str,
) -> Result<String> {
    // C13-H01: When the caller submits an explicit tag (`model:tag`), require an EXACT match on
    // that tag and NEVER fall back to an untagged `target_ref` prefix (so rotating `rnj-1:latest` ->
    // `rnj-1:custom` strictly aborts deletion instead of removing the wrong variant!).
    if trimmed.contains(':') {
        return existing
            .iter()
            .find(|im| im.eq_ignore_ascii_case(trimmed))
            .cloned()
            .ok_or_else(|| {
                anyhow!(
                    "Tag exata `{trimmed}` não foi encontrada no inventário local do Ollama — nenhuma remoção executada."
                )
            });
    }
    if let Some(exact) = existing
        .iter()
        .find(|im| im.eq_ignore_ascii_case(trimmed) || im.eq_ignore_ascii_case(target_ref))
    {
        return Ok(exact.clone());
    }
    if !target_ref.contains(':') {
        let latest = format!("{target_ref}:latest");
        if let Some(exact_latest) = existing.iter().find(|im| im.eq_ignore_ascii_case(&latest)) {
            return Ok(exact_latest.clone());
        }
        let pref = format!("{}:", target_ref.to_ascii_lowercase());
        let matches: Vec<String> = existing
            .iter()
            .filter(|im| im.to_ascii_lowercase().starts_with(&pref))
            .cloned()
            .collect();
        if matches.len() > 1 {
            return Err(anyhow!(
                "Referência ambígua `{target_ref}` corresponde a múltiplos modelos Ollama [{}]. Informe a tag exata para remover.",
                matches.join(", ")
            ));
        }
        if matches.len() == 1 {
            // C14-H01: Never silently redirect a bare ID to a non-`:latest` tag (`rnj-1` -> `rnj-1:custom`)!
            return Err(anyhow!(
                "Tag exata obrigatória para remover `{}` (encontrado `{}`; confirme a tag exata).",
                target_ref,
                matches[0]
            ));
        }
    }
    Err(anyhow!(
        "Modelo `{target_ref}` não foi encontrado no inventário local do Ollama — nenhuma remoção executada."
    ))
}

/// H-05 + C2-H07 + H-06: Exhaustively validated, backend- & origin-qualified disk uninstaller:
/// - Rejects Magnitude and all non-allowlisted backends server-side.
/// - Honors explicit loopback Ollama `endpoint_hint` (rejecting non-loopback or incompatible origins).
/// - Permits managed Qwen4 directory removal ONLY for the exact managed catalog record (NO `fable-5` substring!).
/// - Requires an exact unambiguous Ollama inventory match on the exact target origin before deletion.
/// - Reconciles ONLY lanes whose active backend + origin + model actually match the deleted target!
pub async fn uninstall_model_with_backend(
    model_id: &str,
    backend_hint: Option<&str>,
    endpoint_hint: Option<&str>,
    cfg_lock: Arc<RwLock<EquinoxConfig>>,
    engine: LocalEngineManager,
    db: Db,
    tx: broadcast::Sender<String>,
) -> Result<Value> {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("Informe qual modelo deseja remover."));
    }
    let target_backend = parse_uninstall_backend_hint(backend_hint)?;

    let matching_catalog: Vec<catalog::ModelSpec> = catalog::all_models()
        .into_iter()
        .filter(|m| m.id.eq_ignore_ascii_case(trimmed) || m.source_ref.eq_ignore_ascii_case(trimmed))
        .collect();

    // If the model belongs exclusively to Magnitude (or no Ollama spec exists when Auto), block!
    let has_mag_spec = matching_catalog.iter().any(|m| m.install_method == "magnitude");
    let ollama_spec = matching_catalog.iter().find(|m| m.install_method == "ollama").cloned();
    let qwen4_spec = matching_catalog
        .iter()
        .find(|m| m.install_method == "llama_server_qwen4")
        .cloned();

    if has_mag_spec && target_backend != UninstallTargetBackend::Ollama {
        return Err(anyhow!(
            "O modelo `{trimmed}` pertence ao backend Magnitude e não pode ser removido via Ollama. Remova manualmente pelo CLI do Magnitude ou limpe a faixa Coder em Ajustes."
        ));
    }

    let is_exact_qwen4_record = trimmed.eq_ignore_ascii_case("qwen4-fable5") || qwen4_spec.is_some();
    let is_qwen4_managed = match target_backend {
        UninstallTargetBackend::ManagedQwen4 => {
            if !is_exact_qwen4_record {
                return Err(anyhow!(
                    "Remoção gerenciada aceita apenas o registro exato do Qwen4 (`qwen4` / `qwen4-fable5`), recebido `{trimmed}`."
                ));
            }
            true
        }
        UninstallTargetBackend::Ollama => false,
        UninstallTargetBackend::Auto => is_exact_qwen4_record && ollama_spec.is_none(),
    };

    let (removed_label, freed_gb, primary_was_removed, post_clear_baseline, deleted_ollama_target) = if is_qwen4_managed {
        validate_managed_qwen4_endpoint_hint(endpoint_hint, "Remoção")?;
        let models_dir = EquinoxConfig::home_dir().join("models").join("qwen4-fable5");
        // H-06: Atomically check path containment AND unload the managed child (returning its endpoint)!
        let unloaded_managed_ep = engine.unload_managed_if_under_dir(&models_dir).await?;
        let bytes = dir_size_bytes(&models_dir);
        if models_dir.exists() {
            std::fs::remove_dir_all(&models_dir)
                .with_context(|| format!("Não foi possível remover {}", models_dir.display()))?;
        }
        let (primary_cleared, post_disk_rev, post_act_gen) = {
            let mut cfg = cfg_lock.write().await;
            let ((cleared, disk_rev), act_gen) = commit_local_engine_mutation(&mut cfg, |c| {
                let cleared = reconcile_managed_qwen4_uninstall_config(
                    &mut c.local_engine,
                    &models_dir,
                    unloaded_managed_ep.as_deref(),
                );
                Ok((cleared, c.local_engine.config_revision))
            })?;
            (cleared, disk_rev, act_gen)
        };
        crate::warm_cache::evict_local_engine_caches();
        (
            "Qwen4 35B Coding (Fable-5)".to_string(),
            (bytes as f64 / 1e9 * 10.0).round() / 10.0,
            primary_cleared,
            (post_act_gen, post_disk_rev),
            None,
        )
    } else {
        // H-06 + H5 + F-H02 + F-H03 + C12-L01: Preserve raw untrimmed controls & case-sensitive
        // gateway path prefix, AND reject ambiguous endpoint-less uninstall whenever multiple
        // Ollama servers OR a non-default Ollama server is configured!
        let target_ollama_ep = match raw_endpoint_opt(endpoint_hint) {
            Some(ep) => {
                let norm = validate_local_http_endpoint(ep, true)?;
                let kind = config::LocalEngineConfig::backend_kind_for_endpoint(&norm, "external");
                if kind == "magnitude" || kind == "llama-server" || kind == "lm-studio" {
                    return Err(anyhow!(
                        "Remoção via Ollama bloqueada para o endpoint `{norm}` (classificado como `{kind}`)."
                    ));
                }
                norm
            }
            None => {
                let cfg_snap = cfg_lock.read().await.clone();
                // C11-H02: Inspect ALL configured Ollama endpoints BEFORE loopback filtering so a
                // configured non-loopback Ollama (e.g. `https://ollama.example:11434/v1`) NEVER
                // collapses into an empty list and targets an unrelated `127.0.0.1:11434` daemon!
                let all_configured_eps =
                    configured_all_ollama_endpoints_unfiltered(&cfg_snap.local_engine);
                if all_configured_eps.len() > 1 {
                    return Err(anyhow!(
                        "Desinstalação ambígua para `{trimmed}`: múltiplos servidores Ollama configurados ({}). Informe `endpoint` explicitamente.",
                        all_configured_eps.join(", ")
                    ));
                }
                if let Some(single_ep) = all_configured_eps.first() {
                    // F-H02 Cycle 10 + C11-H02: Permit endpoint-less fallback to `127.0.0.1:11434/v1`
                    // ONLY when the sole configured Ollama endpoint IS canonical IPv4 `127.0.0.1:11434` —
                    // rejecting remote HTTPS, `localhost`, IPv6 `[::1]`, secondary loopback, custom ports, and gateways!
                    if !config::LocalEngineConfig::is_canonical_default_ipv4_ollama_endpoint(single_ep) {
                        return Err(anyhow!(
                            "Desinstalação bloqueada sem `endpoint` explícito para `{trimmed}` porque o Ollama configurado ({single_ep}) difere do padrão IPv4 127.0.0.1:11434. Informe `endpoint` para confirmar qual instalação remover."
                        ));
                    }
                }
                "http://127.0.0.1:11434/v1".to_string()
            }
        };
        let target_ollama_origin =
            config::LocalEngineConfig::ollama_native_api_base_from_endpoint(&target_ollama_ep)
                .ok_or_else(|| anyhow!("Endpoint Ollama inválido para desinstalação: `{target_ollama_ep}`."))?;
        let is_default_ollama = is_default_ollama_installation_origin(&target_ollama_origin);

        // M7 + F-M06: Query live HTTP with typed probe first so HTTP 401/500/parse errors NEVER
        // fall through to `ollama serve` or default-port CLI!
        let (existing, bin) = match detect_ollama_models_probe(&target_ollama_origin).await {
            OllamaTagsProbe::Ready(live) => {
                let b = if is_default_ollama { which_binary("ollama") } else { None };
                (live, b)
            }
            OllamaTagsProbe::ConfirmedOffline if is_default_ollama => {
                let b = which_binary("ollama")
                    .ok_or_else(|| anyhow!("Ollama não encontrado para remover o modelo `{trimmed}`."))?;
                ensure_ollama_running_at(&b, &target_ollama_origin).await?;
                let live = detect_ollama_models_live_http(&target_ollama_origin).await?;
                (live, Some(b))
            }
            OllamaTagsProbe::ConfirmedOffline => {
                return Err(anyhow!(
                    "Servidor Ollama selecionado ({target_ollama_origin}) está offline (conexão recusada em /api/tags)."
                ));
            }
            OllamaTagsProbe::Error(e) => {
                return Err(anyhow!(
                    "Não foi possível consultar o inventário Ollama em `{target_ollama_origin}/api/tags`: {e}"
                ));
            }
        };
        let target_ref = ollama_spec
            .as_ref()
            .map(|s| s.source_ref.as_str())
            .unwrap_or(trimmed);
        let exact_tag = resolve_exact_ollama_uninstall_tag(&existing, trimmed, target_ref)?;

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(25))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()?;
        let del_url = format!("{}/api/delete", target_ollama_origin.trim_end_matches('/'));
        let del_resp = client
            .delete(&del_url)
            .json(&json!({ "name": exact_tag }))
            .send()
            .await;

        let api_ok = del_resp.as_ref().map(|r| r.status().is_success()).unwrap_or(false);
        let auth_rejected = del_resp
            .as_ref()
            .map(|r| matches!(r.status().as_u16(), 401 | 403))
            .unwrap_or(false);
        if !api_ok {
            // F-H02: Permit `ollama rm` CLI fallback ONLY for the verified default local installation
            // (never on auth rejection!) AND bind `OLLAMA_HOST` explicitly to `target_ollama_origin`
            // so ambient `OLLAMA_HOST` can NEVER redirect deletion to another server!
            if let Some(ref b) = bin.filter(|_| is_default_ollama && !auth_rejected) {
                let out = Command::new(b)
                    .env("OLLAMA_HOST", &target_ollama_origin)
                    .args(["rm", &exact_tag])
                    .output()
                    .await
                    .context("Falha ao executar `ollama rm`")?;
                if !out.status.success() {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    return Err(anyhow!(
                        "Não foi possível desinstalar `{exact_tag}` no Ollama: {}",
                        stderr.trim()
                    ));
                }
            } else {
                return Err(anyhow!(
                    "Não foi possível desinstalar `{exact_tag}` em `{del_url}`."
                ));
            }
        }

        let est_gb = ollama_spec.as_ref().map(|s| s.size_gb as f64).unwrap_or(0.0);
        let friendly = ollama_spec
            .as_ref()
            .map(|s| s.name.clone())
            .unwrap_or_else(|| exact_tag.clone());

        let (primary_cleared, post_disk_rev, post_act_gen) = {
            let mut cfg = cfg_lock.write().await;
            let ((cleared, disk_rev), act_gen) = commit_local_engine_mutation(&mut cfg, |c| {
                // H-06 + H5 + F-H03: Reconcile primary ONLY if primary's canonical native Ollama base
                // (preserving case-sensitive gateway prefix!) ACTUALLY matches the deleted Ollama target!
                let primary_base =
                    config::LocalEngineConfig::ollama_native_api_base_from_endpoint(&c.local_engine.endpoint);
                let primary_is_target_ollama = c.local_engine.mode != "managed_llama_server"
                    && primary_base.as_deref() == Some(target_ollama_origin.as_str());
                let primary_model_matches = c.local_engine.model.eq_ignore_ascii_case(&exact_tag)
                    || c.local_engine.model.eq_ignore_ascii_case(trimmed)
                    || c.local_engine.model.eq_ignore_ascii_case(target_ref)
                    || crate::llm::ollama_model_matches(&c.local_engine.model, &exact_tag);
                let did_clear_primary = primary_is_target_ollama && primary_model_matches;
                if did_clear_primary {
                    c.local_engine.model.clear();
                }

                // H-06 + H5 + F-H03: Reconcile coder lane ONLY if the effective coder lane resolves to the exact deleted Ollama base!
                let effective_coder = c.local_engine.for_coder_role();
                let coder_base =
                    config::LocalEngineConfig::ollama_native_api_base_from_endpoint(&effective_coder.endpoint);
                let coder_is_target_ollama = c.local_engine.coder_model.is_some()
                    && effective_coder.mode != "managed_llama_server"
                    && coder_base.as_deref() == Some(target_ollama_origin.as_str())
                    && c.local_engine
                        .coder_backend
                        .as_deref()
                        .map(|b| b.eq_ignore_ascii_case("ollama"))
                        .unwrap_or(primary_is_target_ollama);
                let coder_matched = coder_is_target_ollama
                    && c.local_engine
                        .coder_model
                        .as_deref()
                        .map(|cm| {
                            cm.eq_ignore_ascii_case(&exact_tag)
                                || cm.eq_ignore_ascii_case(trimmed)
                                || cm.eq_ignore_ascii_case(target_ref)
                                || crate::llm::ollama_model_matches(cm, &exact_tag)
                        })
                        .unwrap_or(false);
                if coder_matched {
                    c.local_engine.clear_coder_lane();
                }
                Ok((did_clear_primary, c.local_engine.config_revision))
            })?;
            (cleared, disk_rev, act_gen)
        };
        crate::warm_cache::evict_local_engine_caches();
        (
            friendly,
            (est_gb * 10.0).round() / 10.0,
            primary_cleared,
            (post_act_gen, post_disk_rev),
            Some((target_ollama_ep, target_ollama_origin)),
        )
    };

    // H-06 + F-H02 + F-M06 + C12-M01: Fall back to another installed model ONLY if THIS uninstall
    // actually removed the primary model AND no concurrent writer modified `local_engine` during
    // the asynchronous `detect_ollama_models_at` probe (even if that writer intentionally left `model` empty)!
    let next_active = if primary_was_removed {
        let (fallback_ep, fallback_origin) = deleted_ollama_target.unwrap_or_else(|| {
            (
                "http://127.0.0.1:11434/v1".to_string(),
                "http://127.0.0.1:11434".to_string(),
            )
        });
        let (expected_fallback_act_gen, expected_fallback_disk_rev) = post_clear_baseline;
        let remaining_ollama = detect_ollama_models_at(&fallback_origin).await;
        let mut cfg = cfg_lock.write().await;
        if cfg.local_engine.model.trim().is_empty() {
            let _ = commit_local_engine_mutation_if_unmodified(
                &mut cfg,
                expected_fallback_act_gen,
                expected_fallback_disk_rev,
                |c| {
                    if c.local_engine.model.trim().is_empty() {
                        if let Some(best) = select_fallback_model_after_uninstall(&remaining_ollama) {
                            c.local_engine.set_primary_endpoint_with_backend(
                                fallback_ep.clone(),
                                Some("auto"),
                                Some("ollama"),
                            );
                            c.local_engine.model = best;
                        } else if has_qwen4_fable_files() {
                            c.local_engine.set_primary_endpoint(
                                "http://127.0.0.1:8080/v1".to_string(),
                                Some("managed_llama_server"),
                            );
                            c.local_engine.model = "Qwen4-35B-A3B-Fable-5-Coding-Distilled".to_string();
                        }
                    }
                    Ok(())
                },
            )
            .context("Modelo removido, mas falhou ao persistir o modelo reserva em config.toml")?;
        }
        cfg.local_engine.model.clone()
    } else {
        cfg_lock.read().await.local_engine.model.clone()
    };

    let space_note = if freed_gb > 0.1 {
        format!(" (~{freed_gb:.1} GB liberados)")
    } else {
        String::new()
    };
    let switch_note = if !next_active.trim().is_empty() {
        format!(" Modelo ativo agora: {next_active}.")
    } else {
        " Nenhum modelo local ativo no momento.".to_string()
    };
    let msg = format!("{removed_label} desinstalado com sucesso{space_note}.{switch_note}");
    let _ = db.log_event("engine", "local", &format!("Modelo removido: {removed_label}"), &msg, 0, 0);
    let _ = tx.send(json!({"type": "setup_updated", "data": {"removed": trimmed, "active_model": next_active}}).to_string());

    Ok(json!({
        "ok": true,
        "removed": trimmed,
        "freed_gb": freed_gb,
        "active_model": next_active,
        "message": msg
    }))
}

fn dir_size_bytes(path: &std::path::Path) -> u64 {
    if !path.exists() {
        return 0;
    }
    walkdir::WalkDir::new(path)
        .into_iter()
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

fn select_fallback_model_after_uninstall(ollama_models: &[String]) -> Option<String> {
    // Prefer stronger coding models over tiny 1.5B/3B fallbacks
    let preferred_prefixes = ["gpt-oss", "qwen4", "qwen3-coder", "devstral", "qwen3.5", "gemma4:12b", "gemma4:26b"];
    for pref in preferred_prefixes {
        if let Some(m) = ollama_models
            .iter()
            .find(|im| im.to_ascii_lowercase().starts_with(pref))
        {
            return Some(m.clone());
        }
    }
    ollama_models.first().cloned()
}

async fn ensure_ollama_running_at(bin: &PathBuf, ollama_base: &str) -> Result<()> {
    let base = ollama_base.trim_end_matches('/');
    // F-M06: Reuse typed probe FIRST so HTTP 401/500 or malformed JSON NEVER triggers `ollama serve`!
    match detect_ollama_models_probe(base).await {
        OllamaTagsProbe::Ready(_) => return Ok(()),
        OllamaTagsProbe::Error(e) => {
            return Err(anyhow!(
                "Servidor Ollama em `{base}/api/tags` respondeu com erro (não será reiniciado automaticamente): {e}"
            ));
        }
        OllamaTagsProbe::ConfirmedOffline => {}
    }
    let mut cmd = std::process::Command::new(bin);
    // F-H02: Bind `OLLAMA_HOST` explicitly to the verified loopback `ollama_base`!
    cmd.env("OLLAMA_HOST", base)
        .arg("serve")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(models_dir) = crate::llm::resolve_ollama_models_dir() {
        cmd.env("OLLAMA_MODELS", models_dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000 | 0x00000008); // CREATE_NO_WINDOW | DETACHED_PROCESS
    }
    let _ = cmd.spawn();
    for _ in 0..16 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if matches!(detect_ollama_models_probe(base).await, OllamaTagsProbe::Ready(_)) {
            return Ok(());
        }
    }
    // F-M06: Never report success after exhausting startup retries!
    Err(anyhow!(
        "Timeout aguardando o daemon Ollama responder em `{base}/api/tags` após iniciar `ollama serve`."
    ))
}

/// Downloads official llama-server binary (CUDA + cudart on NVIDIA Windows, or macOS arm64 / CPU),
/// downloads Qwen4-35B-A3B-Fable-5-Coding-Distilled IQ4_XS + exact unsloth PLE engram file,
/// renames `.gguf_file` -> `.gguf`, writes config.toml and starts llama-server automatically.
pub async fn start_qwen4_install(
    cfg_lock: Arc<RwLock<EquinoxConfig>>,
    engine: LocalEngineManager,
    job: Arc<RwLock<InstallJobState>>,
    db: Db,
    tx: broadcast::Sender<String>,
) -> Result<InstallJobState> {
    start_qwen4_install_with_baseline(cfg_lock, engine, job, db, tx, None).await
}

async fn start_qwen4_install_with_baseline(
    cfg_lock: Arc<RwLock<EquinoxConfig>>,
    engine: LocalEngineManager,
    job: Arc<RwLock<InstallJobState>>,
    db: Db,
    tx: broadcast::Sender<String>,
    entry_baseline: Option<(u64, u64)>,
) -> Result<InstallJobState> {
    let (reserved_act_gen, reserved_disk_rev) = match entry_baseline {
        Some(pair) => pair,
        None => {
            let guard = cfg_lock.read().await;
            (
                current_activation_generation(),
                guard.local_engine.config_revision,
            )
        }
    };
    let uvx = which_binary("uvx").or_else(|| which_binary("hf")).ok_or_else(|| {
        anyhow!("Não encontrei `uvx` nem `hf` para baixar do Hugging Face. Instale `uv` ou escolha Qwen 4 via Ollama.")
    })?;

    // M-09 + M4 + F-M03 + C11-M01: Reserve installation job using the pre-preflight baseline
    // `(reserved_act_gen, reserved_disk_rev)` so newer in-process or CLI writes are never overwritten!
    let (my_job_id, initial) = {
        let mut cur = job.write().await;
        if cur.state == "running" {
            return Ok(cur.clone());
        }
        let jid = next_install_job_id();
        let st = InstallJobState {
            state: "running".to_string(),
            percent: 5,
            step: "Preparando motor local e modelo Qwen4-35B…".to_string(),
            message: "Tudo será instalado dentro de ~/.equinox sem alterar seu sistema.".to_string(),
            job_id: jid,
            instance_id: daemon_instance_id(),
            revision: next_install_revision(),
            outcome_code: None,
            model_name: Some("Qwen4-35B Coding (Fable-5)".to_string()),
            backend: Some("llama-server".to_string()),
        };
        *cur = st.clone();
        (jid, st)
    };
    let _ = tx.send(json!({"type": "setup_updated", "data": initial}).to_string());

    tokio::spawn(async move {
        let hw = config::detect_hardware();
        let cfg_snapshot = cfg_lock.read().await.clone();

        // Step 1: Ensure llama-server binary exists (auto-download official release if missing!)
        let mut llama_bin = find_llama_server_bin(&cfg_snapshot);
        if llama_bin.is_none() {
            set_job_progress_owned(
                &job,
                &tx,
                my_job_id,
                12,
                "Baixando motor oficial llama-server (CUDA)…",
                "Obtendo última versão oficial de ggml-org/llama.cpp para sua placa de vídeo.",
            )
            .await;
            match auto_install_llama_server(&hw).await {
                Ok(p) => llama_bin = Some(p),
                Err(e) => {
                    set_job_error_owned(
                        &job,
                        &tx,
                        my_job_id,
                        format!("Falha ao baixar llama-server automático: {e}. Dica: use o Qwen 4 via Ollama (1 clique)!"),
                    )
                    .await;
                    return;
                }
            }
        }

        let models_dir = EquinoxConfig::home_dir().join("models").join("qwen4-fable5");
        if let Err(e) = std::fs::create_dir_all(&models_dir) {
            set_job_error_owned(&job, &tx, my_job_id, format!("Erro ao criar pasta: {e}")).await;
            return;
        }
        let dir_str = models_dir.to_string_lossy().to_string();
        let is_uvx = uvx
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase().contains("uvx"))
            .unwrap_or(false);

        // Step 2: Fine-tune GGUF
        set_job_progress_owned(
            &job,
            &tx,
            my_job_id,
            30,
            "Baixando Qwen4-35B Coding (Fable-5 IQ4_XS)…",
            "Arquivo principal (~14 GB). Você pode minimizar ou continuar usando o Equinox.",
        )
        .await;

        let mut cmd1 = Command::new(&uvx);
        if is_uvx {
            cmd1.args(["--from", "huggingface_hub", "hf"]);
        }
        cmd1.args([
            "download",
            "banyohavlusu23/Qwen4-35B-A3B-Fable-5-Coding-Distilled-GGUF",
            "--include",
            "*IQ4_XS*",
            "--local-dir",
            &dir_str,
        ]);
        match cmd1.output().await {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr);
                set_job_error_owned(
                    &job,
                    &tx,
                    my_job_id,
                    format!("Falha ao baixar Qwen4 GGUF: {}", err.chars().take(260).collect::<String>()),
                )
                .await;
                return;
            }
            Err(e) => {
                set_job_error_owned(&job, &tx, my_job_id, format!("Erro ao executar downloader: {e}")).await;
                return;
            }
        }

        // Step 3: Exact Unsloth Engram/PLE table matched to system RAM
        let engram_rel = if hw.ram_total_mb >= 48_000 {
            "engram/Qwen4-35B-A3B-engram-Q8_0.gguf_file"
        } else {
            "engram/Qwen4-35B-A3B-engram-IQ4_NL.gguf_file"
        };
        set_job_progress_owned(
            &job,
            &tx,
            my_job_id,
            65,
            "Baixando tabela Engram/PLE do Qwen4…",
            &format!("Baixando {engram_rel} (fica na RAM/SSD para poupar VRAM)."),
        )
        .await;

        let mut cmd2 = Command::new(&uvx);
        if is_uvx {
            cmd2.args(["--from", "huggingface_hub", "hf"]);
        }
        cmd2.args([
            "download",
            "unsloth/Qwen4-35B-A3B-GGUF",
            engram_rel,
            "--local-dir",
            &dir_str,
        ]);
        let _ = cmd2.output().await;

        // Rename .gguf_file -> .gguf so llama-server accepts it cleanly
        let downloaded_engram = models_dir.join(engram_rel);
        let renamed_engram = models_dir.join(engram_rel.trim_end_matches("_file"));
        if downloaded_engram.is_file() && !renamed_engram.is_file() {
            let _ = std::fs::rename(&downloaded_engram, &renamed_engram);
        }

        let mut model_gguf: Option<String> = None;
        for e in walkdir::WalkDir::new(&models_dir).into_iter().flatten() {
            let p = e.path();
            if p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("gguf") {
                let name = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !name.contains("engram") && !name.contains("ple") {
                    model_gguf = Some(p.to_string_lossy().replace('\\', "/"));
                    break;
                }
            }
        }

        let ple_gguf = if renamed_engram.is_file() {
            Some(renamed_engram.to_string_lossy().replace('\\', "/"))
        } else {
            None
        };

        if let Some(mpath) = model_gguf {
            let qwen_act_gen = {
                let mut cfg = cfg_lock.write().await;
                match commit_local_engine_mutation_if_unmodified(
                    &mut cfg,
                    reserved_act_gen,
                    reserved_disk_rev,
                    |c| {
                        // H-01: Clear stale primary credentials when switching to managed llama-server!
                        c.local_engine.set_primary_endpoint(
                            "http://127.0.0.1:8080/v1".to_string(),
                            Some("managed_llama_server"),
                        );
                        c.local_engine.model = "Qwen4-35B-A3B-Fable-5-Coding-Distilled".to_string();
                        c.local_engine.llama_server_bin =
                            llama_bin.map(|p| p.to_string_lossy().replace('\\', "/"));
                        c.local_engine.model_path = Some(mpath);
                        c.local_engine.ple_path = ple_gguf;
                        c.local_engine.gpu_layers = -1; // smart --fit on (prevents OOM on 8/12/16GB GPUs)
                        c.local_engine.lazy_mode = "on".to_string();
                        c.local_engine.extra_args = vec![];
                        Ok(())
                    },
                ) {
                    Ok(Some((_, g))) => g,
                    Ok(None) => {
                        drop(cfg);
                        mark_job_superseded_owned(&job, &tx, my_job_id).await;
                        crate::warm_cache::evict_local_engine_caches();
                        return;
                    }
                    Err(e) => {
                        drop(cfg);
                        set_job_error_owned(
                            &job,
                            &tx,
                            my_job_id,
                            format!(
                                "Qwen4-35B foi baixado, mas falhou ao persistir a configuração em config.toml: {e}"
                            ),
                        )
                        .await;
                        let _ = db.log_event(
                            "engine",
                            "local",
                            "Falha ao ativar Qwen4-35B Coding (Fable-5)",
                            &format!("{e}"),
                            0,
                            0,
                        );
                        return;
                    }
                }
            };
            crate::warm_cache::evict_local_engine_caches();

            set_job_progress_owned(
                &job,
                &tx,
                my_job_id,
                92,
                "Iniciando Qwen4-35B no motor local…",
                "Carregando modelo no llama-server gerenciado.",
            )
            .await;

            // M-11 + H-05 + L5 + F-M03: Preserve full `routing.min_free_ram_mb`, verify `status == "ready"`,
            // validate activation generation before publishing completion, and keep success wording hardware-neutral!
            let cfg_now = cfg_lock.read().await.clone();
            match engine.start_managed_for_config(&cfg_now).await {
                Ok(st) if st.status == "ready" => {
                    let done = InstallJobState {
                        state: "done".to_string(),
                        percent: 100,
                        step: "Pronto!".to_string(),
                        message: "Qwen4-35B Coding (Fable-5) instalado e pronto no motor local!".to_string(),
                        job_id: my_job_id,
                        instance_id: daemon_instance_id(),
                        revision: 0,
                        outcome_code: Some("qwen4_ready".to_string()),
                        model_name: Some("Qwen4-35B Coding (Fable-5)".to_string()),
                        backend: Some("llama-server".to_string()),
                    };
                    let published =
                        set_job_done_owned(&job, &tx, my_job_id, Some(qwen_act_gen), done.clone()).await;
                    let _ = db.log_event("engine", "local", "Qwen4-35B Coding (Fable-5) pronto", &done.message, 0, 0);
                    if published {
                        notify::send_desktop_notification(
                            "Equinox — Qwen4-35B pronto!",
                            "Qwen4-35B Coding (Fable-5) instalado e pronto no motor local.",
                        );
                    }
                }
                Ok(st) => {
                    let reason = st
                        .last_error
                        .unwrap_or_else(|| format!("status atual: {}", st.status));
                    set_job_error_owned(
                        &job,
                        &tx,
                        my_job_id,
                        format!(
                            "Qwen4-35B foi baixado e configurado, mas o motor gerenciado não ficou pronto ({reason})."
                        ),
                    )
                    .await;
                }
                Err(e) => {
                    set_job_error_owned(
                        &job,
                        &tx,
                        my_job_id,
                        format!(
                            "Qwen4-35B foi baixado e configurado, mas falhou ao iniciar no motor local: {e}"
                        ),
                    )
                    .await;
                }
            }
        } else {
            set_job_error_owned(
                &job,
                &tx,
                my_job_id,
                "Download concluído, mas nenhum arquivo .gguf foi encontrado na pasta.".to_string(),
            )
            .await;
        }
    });

    Ok(initial)
}

fn magnitude_cli_host_id(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("windows", "x86_64") => Some("windows-x64-msvc"),
        ("windows", "aarch64") => Some("windows-arm64-msvc"),
        ("macos", "aarch64") => Some("darwin-arm64"),
        ("macos", "x86_64") => Some("darwin-x64"),
        ("linux", "x86_64") => Some("linux-x64-gnu"),
        ("linux", "aarch64") => Some("linux-arm64-gnu"),
        _ => None,
    }
}

fn validate_magnitude_release_url(url: &str) -> Result<()> {
    let trimmed = url.trim();
    if !trimmed.starts_with("https://github.com/magnitudedev/magnitude/releases/download/") {
        return Err(anyhow!(
            "URL de download Magnitude rejeitada (fora do repositório oficial): {trimmed}"
        ));
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(anyhow!("URL de download Magnitude contém caracteres inválidos."));
    }
    Ok(())
}

/// Validates and selects the exact `cli-only-<host>` bundle entry from `magnitude-release.json`.
pub fn select_magnitude_cli_artifact(
    manifest: &Value,
    os: &str,
    arch: &str,
) -> Result<(String, String, u64, String)> {
    let host_id = magnitude_cli_host_id(os, arch)
        .ok_or_else(|| anyhow!("Plataforma sem bundle Magnitude cli-only suportado: {os}/{arch}"))?;
    let target_id = format!("cli-only-{host_id}");
    let artifacts = manifest
        .get("artifacts")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("Manifesto magnitude-release.json inválido (sem `artifacts`)."))?;
    let entry = artifacts
        .iter()
        .find(|a| a.get("id").and_then(|v| v.as_str()) == Some(target_id.as_str()))
        .ok_or_else(|| anyhow!("Artefato `{target_id}` ausente em magnitude-release.json."))?;
    let filename = entry
        .get("filename")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("Artefato `{target_id}` sem `filename`."))?
        .to_string();
    if filename.is_empty()
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains("..")
        || !filename.ends_with(".tar.gz")
    {
        return Err(anyhow!("Nome de arquivo Magnitude inválido/inseguro: `{filename}`"));
    }
    let bytes = entry
        .get("bytes")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| anyhow!("Artefato `{target_id}` sem `bytes`."))?;
    const MAX_BUNDLE_BYTES: u64 = 512 * 1024 * 1024;
    if bytes == 0 || bytes > MAX_BUNDLE_BYTES {
        return Err(anyhow!("Tamanho de bundle Magnitude inválido: {bytes} bytes"));
    }
    let sha256 = entry
        .get("sha256")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("Artefato `{target_id}` sem `sha256`."))?
        .to_ascii_lowercase();
    if sha256.len() != 64 || !sha256.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(anyhow!("SHA-256 inválido no manifesto Magnitude para `{target_id}`."));
    }
    Ok((target_id, filename, bytes, sha256))
}

fn is_reparse_or_symlink(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        return (meta.file_attributes() & 0x0400) != 0;
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn magnitude_install_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn validate_magnitude_version(ver: &str) -> Result<String> {
    let v = ver.trim();
    if v.is_empty()
        || v.len() > 96
        || v.contains('/')
        || v.contains('\\')
        || v.contains("..")
        || !v
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
    {
        return Err(anyhow!("Versão Magnitude inválida no manifesto: `{v}`"));
    }
    Ok(v.to_string())
}

async fn resolve_magnitude_bundle_download(
    client: &reqwest::Client,
) -> Result<(String, String, String, u64, String)> {
    // Primary: official GitHub latest release manifest (`magnitude-release.json`).
    let gh_res = client
        .get("https://api.github.com/repos/magnitudedev/magnitude/releases/latest")
        .send()
        .await;
    if let Ok(resp) = gh_res {
        if resp.status().is_success() {
            if let Ok(rel) = resp.json::<Value>().await {
                if let Some(assets) = rel.get("assets").and_then(|v| v.as_array()) {
                    let manifest_url = assets
                        .iter()
                        .find(|a| a.get("name").and_then(|s| s.as_str()) == Some("magnitude-release.json"))
                        .and_then(|a| a.get("browser_download_url").and_then(|s| s.as_str()));
                    if let Some(murl) = manifest_url {
                        if validate_magnitude_release_url(murl).is_ok() {
                            if let Ok(mresp) = client.get(murl).send().await {
                                if mresp.status().is_success() {
                                    if let Ok(manifest) = mresp.json::<Value>().await {
                                        let ver = validate_magnitude_version(
                                            manifest
                                                .get("version")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or(""),
                                        )?;
                                        let (_id, filename, bytes, sha256) = select_magnitude_cli_artifact(
                                            &manifest,
                                            std::env::consts::OS,
                                            std::env::consts::ARCH,
                                        )?;
                                        let dl_url = assets
                                            .iter()
                                            .find(|a| {
                                                a.get("name").and_then(|s| s.as_str())
                                                    == Some(filename.as_str())
                                            })
                                            .and_then(|a| {
                                                a.get("browser_download_url")
                                                    .and_then(|s| s.as_str())
                                            })
                                            .ok_or_else(|| {
                                                anyhow!("Asset `{filename}` ausente no release do Magnitude.")
                                            })?;
                                        validate_magnitude_release_url(dl_url)?;
                                        return Ok((dl_url.to_string(), filename, ver, bytes, sha256));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Fallback: official magnitude.dev signed offer endpoint (returns exact same GitHub URL + SHA-256 + bytes).
    let os_q = match std::env::consts::OS {
        "windows" => "windows",
        "macos" => "darwin",
        _ => "linux",
    };
    let arch_q = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        _ => "x64",
    };
    let offer_url = format!(
        "https://magnitude.dev/api/installer?os={os_q}&arch={arch_q}&package=cli-only&offer=1"
    );
    let offer: Value = client
        .get(&offer_url)
        .send()
        .await
        .context("Falha ao consultar oferta oficial do Magnitude")?
        .error_for_status()
        .context("Servidor oficial Magnitude retornou erro ao buscar release")?
        .json()
        .await
        .context("Oferta Magnitude em formato inválido")?;
    let ver = validate_magnitude_version(
        offer
            .pointer("/release/version")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    )?;
    let dl_url = offer
        .get("download")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("Oferta Magnitude sem URL `download`."))?
        .to_string();
    validate_magnitude_release_url(&dl_url)?;
    let bytes = offer
        .pointer("/release/bytes")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| anyhow!("Oferta Magnitude sem `release.bytes`."))?;
    let sha256 = offer
        .pointer("/release/sha256")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("Oferta Magnitude sem `release.sha256`."))?
        .to_ascii_lowercase();
    if bytes == 0 || bytes > 512 * 1024 * 1024 || sha256.len() != 64 || !sha256.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(anyhow!("Oferta Magnitude falhou validação de tamanho/SHA-256."));
    }
    let filename = dl_url
        .rsplit('/')
        .next()
        .unwrap_or("magnitude-cli-only.tar.gz")
        .to_string();
    Ok((dl_url, filename, ver, bytes, sha256))
}

/// Pure-Rust SHA-256 verified auto-installer for the official Magnitude `cli-only` bundle.
/// Installs using the exact official layout (`~/.magnitude/cli/<version>/` + `current`)
/// required by Magnitude's self-integrity check (preserving Apache-2.0 `LICENSE`).
pub async fn auto_install_magnitude_bundle(
    job: Option<&Arc<RwLock<InstallJobState>>>,
    tx: Option<&broadcast::Sender<String>>,
    owner_job_id: Option<u64>,
) -> Result<PathBuf> {
    let _guard = magnitude_install_lock().lock().await;
    if let Some(existing) = LocalEngineManager::find_magnitude_bin() {
        return Ok(PathBuf::from(existing));
    }

    let client = reqwest::Client::builder()
        .user_agent(concat!("Equinox-Hub/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(300))
        .build()?;

    if let (Some(j), Some(t), Some(jid)) = (job, tx, owner_job_id) {
        set_job_progress_owned(
            j,
            t,
            jid,
            10,
            "Preparando motor Magnitude MoE integrado…",
            "Verificando último release oficial e checksum SHA-256.",
        )
        .await;
    }

    let (dl_url, filename, version, expected_bytes, expected_sha256) =
        resolve_magnitude_bundle_download(&client).await?;

    let home = dirs::home_dir().ok_or_else(|| anyhow!("Diretório home não encontrado."))?;
    let cli_root = home.join(".magnitude").join("cli");
    let dest_dir = cli_root.join(&version);
    std::fs::create_dir_all(&cli_root)?;
    let tmp_archive = cli_root.join(".download.tar.gz");
    let staging_dir = cli_root.join(format!(".staging-{version}"));
    let _ = std::fs::remove_file(&tmp_archive);
    let _ = std::fs::remove_dir_all(&staging_dir);
    std::fs::create_dir_all(&staging_dir)?;

    let mut resp = client
        .get(&dl_url)
        .send()
        .await
        .with_context(|| format!("Falha ao baixar {filename}"))?
        .error_for_status()
        .with_context(|| format!("HTTP inválido ao baixar {filename}"))?;
    let final_url = resp.url().as_str();
    if !final_url.starts_with("https://") {
        let _ = std::fs::remove_dir_all(&staging_dir);
        return Err(anyhow!("Redirect inseguro (não-HTTPS) ao baixar Magnitude."));
    }

    use sha2::{Digest, Sha256};
    use std::io::Write;

    let mut file = std::fs::File::create(&tmp_archive)?;
    let mut hasher = Sha256::new();
    let mut total_bytes: u64 = 0;
    let mut last_pct: u8 = 12;

    while let Some(chunk) = resp.chunk().await.context("Falha no download do bundle Magnitude")? {
        total_bytes = total_bytes.saturating_add(chunk.len() as u64);
        if total_bytes > expected_bytes {
            drop(file);
            let _ = std::fs::remove_file(&tmp_archive);
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(anyhow!(
                "Download Magnitude excedeu o tamanho esperado ({expected_bytes} bytes)."
            ));
        }
        hasher.update(&chunk);
        file.write_all(&chunk)?;

        let pct = (12u64 + (total_bytes.saturating_mul(68) / expected_bytes.max(1))).min(80) as u8;
        if pct >= last_pct + 4 {
            last_pct = pct;
            if let (Some(j), Some(t), Some(jid)) = (job, tx, owner_job_id) {
                let mb_done = total_bytes as f64 / (1024.0 * 1024.0);
                let mb_tot = expected_bytes as f64 / (1024.0 * 1024.0);
                set_job_progress_owned(
                    j,
                    t,
                    jid,
                    pct,
                    "Baixando motor Magnitude MoE integrado…",
                    &format!("{mb_done:.1} MB / {mb_tot:.1} MB — verificado por SHA-256."),
                )
                .await;
            }
        }
    }
    file.flush()?;
    drop(file);

    if total_bytes != expected_bytes {
        let _ = std::fs::remove_file(&tmp_archive);
        let _ = std::fs::remove_dir_all(&staging_dir);
        return Err(anyhow!(
            "Download Magnitude incompleto ({total_bytes} / {expected_bytes} bytes)."
        ));
    }
    let got_sha256 = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    if got_sha256 != expected_sha256 {
        let _ = std::fs::remove_file(&tmp_archive);
        let _ = std::fs::remove_dir_all(&staging_dir);
        return Err(anyhow!(
            "Checksum SHA-256 do Magnitude não confere (esperado {expected_sha256}, obtido {got_sha256})."
        ));
    }

    if let (Some(j), Some(t), Some(jid)) = (job, tx, owner_job_id) {
        set_job_progress_owned(
            j,
            t,
            jid,
            84,
            "Verificando e extraindo motor Magnitude…",
            "Checksum SHA-256 validado com sucesso.",
        )
        .await;
    }

    let tar_out = Command::new("tar")
        .arg("-xf")
        .arg(&tmp_archive)
        .arg("-C")
        .arg(&staging_dir)
        .output()
        .await
        .context("Falha ao executar `tar` para extrair bundle Magnitude")?;
    let _ = std::fs::remove_file(&tmp_archive);
    if !tar_out.status.success() {
        let _ = std::fs::remove_dir_all(&staging_dir);
        return Err(anyhow!(
            "Falha ao extrair bundle Magnitude: {}",
            String::from_utf8_lossy(&tar_out.stderr).trim()
        ));
    }

    let exe_name = if cfg!(windows) { "magnitude.exe" } else { "magnitude" };
    let mut found_exe_dir: Option<PathBuf> = None;
    for entry in walkdir::WalkDir::new(&staging_dir).into_iter() {
        let entry = entry?;
        let meta = std::fs::symlink_metadata(entry.path())?;
        if is_reparse_or_symlink(&meta) {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(anyhow!(
                "Bundle Magnitude contém symlink/reparse point bloqueado: {}",
                entry.path().display()
            ));
        }
        if meta.is_file()
            && entry
                .file_name()
                .to_string_lossy()
                .eq_ignore_ascii_case(exe_name)
        {
            found_exe_dir = entry.path().parent().map(|p| p.to_path_buf());
        }
    }
    let Some(src_dir) = found_exe_dir else {
        let _ = std::fs::remove_dir_all(&staging_dir);
        return Err(anyhow!("Executável `{exe_name}` não encontrado no bundle Magnitude."));
    };

    if dest_dir.exists() {
        let _ = std::fs::remove_dir_all(&dest_dir);
    }
    std::fs::create_dir_all(&dest_dir)?;

    for entry in std::fs::read_dir(&src_dir)? {
        let entry = entry?;
        let meta = std::fs::symlink_metadata(entry.path())?;
        if !meta.is_file() || is_reparse_or_symlink(&meta) {
            continue;
        }
        let target = dest_dir.join(entry.file_name());
        if target.exists() {
            let _ = std::fs::remove_file(&target);
        }
        std::fs::rename(entry.path(), &target)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let name = entry.file_name().to_string_lossy().to_string();
            if name == "magnitude" || name == "magnitude-service" || name == "magnitude-launcher" {
                let mut perms = std::fs::metadata(&target)?.permissions();
                perms.set_mode(0o755);
                let _ = std::fs::set_permissions(&target, perms);
            }
        }
    }
    let _ = std::fs::remove_dir_all(&staging_dir);
    std::fs::write(cli_root.join("current"), format!("{version}\n"))?;

    let final_bin = dest_dir.join(exe_name);
    if !final_bin.is_file() {
        return Err(anyhow!("Instalação Magnitude incompleta: `{}` ausente.", final_bin.display()));
    }
    tracing::info!("Magnitude bundled runtime v{version} installed & SHA-256 verified at {}", final_bin.display());
    Ok(final_bin)
}

/// Ensures Magnitude is installed (auto-provisioning the SHA-256 verified bundle inside
/// `~/.equinox/bin/magnitude/` if absent) AND running on `http://127.0.0.1:10100`.
pub async fn ensure_magnitude_installed_and_started(
    engine: &LocalEngineManager,
    job: &Arc<RwLock<InstallJobState>>,
    tx: &broadcast::Sender<String>,
) -> Result<bool> {
    let mut reserved_job_id: Option<u64> = None;
    if LocalEngineManager::find_magnitude_bin().is_none() {
        let jid = {
            let mut cur = job.write().await;
            if cur.state == "running" && cur.backend.as_deref() == Some("magnitude") {
                None
            } else {
                let id = next_install_job_id();
                let st = InstallJobState {
                    state: "running".to_string(),
                    percent: 5,
                    step: "Preparando motor Magnitude MoE integrado…".to_string(),
                    message: "Configuração automática única (SHA-256 verificado).".to_string(),
                    job_id: id,
                    instance_id: daemon_instance_id(),
                    revision: next_install_revision(),
                    outcome_code: None,
                    model_name: Some("Magnitude Engine".to_string()),
                    backend: Some("magnitude".to_string()),
                };
                *cur = st.clone();
                let _ = tx.send(json!({"type": "setup_updated", "data": st}).to_string());
                Some(id)
            }
        };
        reserved_job_id = jid;
        if let Err(e) = auto_install_magnitude_bundle(Some(job), Some(tx), reserved_job_id).await {
            if let Some(id) = reserved_job_id {
                set_job_error_owned(job, tx, id, e.to_string()).await;
            }
            return Err(e);
        }
    }

    if let Some(id) = reserved_job_id {
        set_job_progress_owned(
            job,
            tx,
            id,
            92,
            "Iniciando motor Magnitude (:10100)…",
            "Conectando automaticamente ao Equinox.",
        )
        .await;
    }

    let online = engine.try_start_magnitude().await;
    bump_setup_revision();
    crate::warm_cache::evict_prefix("topology");
    crate::warm_cache::evict_prefix("models:");
    crate::warm_cache::evict_local_engine_caches();

    if let Some(id) = reserved_job_id {
        if online {
            let done = InstallJobState {
                state: "done".to_string(),
                percent: 100,
                step: "Motor Magnitude pronto!".to_string(),
                message: "Magnitude instalado e ativo em http://127.0.0.1:10100.".to_string(),
                job_id: id,
                instance_id: daemon_instance_id(),
                revision: next_install_revision(),
                outcome_code: Some("magnitude_ready".to_string()),
                model_name: Some("Magnitude Engine".to_string()),
                backend: Some("magnitude".to_string()),
            };
            let _ = set_job_done_owned(job, tx, id, None, done).await;
        } else {
            set_job_error_owned(
                job,
                tx,
                id,
                "Magnitude instalado, mas não respondeu em :10100. Tente clicar em Ativar novamente."
                    .to_string(),
            )
            .await;
        }
    } else if online {
        let _ = tx.send(json!({"type": "setup_updated", "data": {"magnitude_online": true}}).to_string());
    }
    Ok(online)
}

async fn auto_install_llama_server(hw: &config::HardwareProfile) -> Result<PathBuf> {
    let bin_dir = EquinoxConfig::home_dir().join("bin");
    std::fs::create_dir_all(&bin_dir)?;

    let client = reqwest::Client::builder()
        .user_agent("Equinox-Hub/0.1")
        .timeout(Duration::from_secs(300))
        .build()?;

    // Query recent releases (not /latest, because source-only tags like v1.1.1 have zero binary assets)
    let releases: Value = client
        .get("https://api.github.com/repos/ggml-org/llama.cpp/releases?per_page=15")
        .send()
        .await?
        .json()
        .await?;

    let rel_list = releases
        .as_array()
        .ok_or_else(|| anyhow!("Resposta inesperada da API do GitHub ao buscar llama.cpp"))?;

    let mut urls: Vec<(String, String)> = Vec::new();
    for rel in rel_list {
        let Some(assets) = rel.get("assets").and_then(|a| a.as_array()) else {
            continue;
        };
        if assets.is_empty() {
            continue;
        }
        urls = select_llama_assets_for_platform(assets, hw.gpu.is_some());
        if !urls.is_empty() {
            break;
        }
    }

    if urls.is_empty() {
        return Err(anyhow!(
            "Nenhum pacote pré-compilado compatível encontrado nos últimos releases do llama.cpp."
        ));
    }

    for (fname, url) in urls {
        let zip_path = bin_dir.join(&fname);
        let bytes = client.get(&url).send().await?.bytes().await?;
        std::fs::write(&zip_path, &bytes)?;
        let out = Command::new("tar")
            .arg("-xf")
            .arg(&zip_path)
            .arg("-C")
            .arg(&bin_dir)
            .output()
            .await
            .context("Falha ao extrair pacote com tar")?;
        let _ = std::fs::remove_file(&zip_path);
        if !out.status.success() {
            return Err(anyhow!("Erro ao extrair {fname}"));
        }
    }

    let exe_name = if cfg!(windows) {
        "llama-server.exe"
    } else {
        "llama-server"
    };
    for entry in walkdir::WalkDir::new(&bin_dir).into_iter().flatten() {
        if entry.file_type().is_file()
            && entry
                .file_name()
                .to_string_lossy()
                .eq_ignore_ascii_case(exe_name)
        {
            return Ok(entry.path().to_path_buf());
        }
    }
    Err(anyhow!(
        "Arquivo `{exe_name}` não encontrado após extrair llama.cpp."
    ))
}

fn select_llama_assets_for_platform(assets: &[Value], has_nvidia: bool) -> Vec<(String, String)> {
    let mut urls: Vec<(String, String)> = Vec::new();
    let get_pair = |a: &Value| -> Option<(String, String)> {
        Some((
            a.get("name")?.as_str()?.to_string(),
            a.get("browser_download_url")?.as_str()?.to_string(),
        ))
    };

    if cfg!(windows) {
        if has_nvidia {
            // Prefer CUDA 12.4 x64 (broadest driver compatibility on 12.x & 13.x drivers), else any CUDA x64
            let cuda_bin = assets
                .iter()
                .find(|a| {
                    let n = a.get("name").and_then(|s| s.as_str()).unwrap_or("");
                    n.contains("bin-win-cuda-12.4-x64.zip") && !n.starts_with("cudart")
                })
                .or_else(|| {
                    assets.iter().find(|a| {
                        let n = a.get("name").and_then(|s| s.as_str()).unwrap_or("");
                        n.contains("bin-win-cuda-")
                            && n.ends_with("-x64.zip")
                            && !n.starts_with("cudart")
                    })
                });
            if let Some(a) = cuda_bin {
                if let Some((name, url)) = get_pair(a) {
                    let cuda_ver = name
                        .split("bin-win-")
                        .nth(1)
                        .and_then(|s| s.strip_suffix("-x64.zip"))
                        .unwrap_or("cuda-12.4")
                        .to_string();
                    urls.push((name, url));
                    if let Some(rt) = assets.iter().find(|a| {
                        let n = a.get("name").and_then(|s| s.as_str()).unwrap_or("");
                        n.starts_with("cudart-llama-bin-win-")
                            && n.contains(&cuda_ver)
                            && n.ends_with("-x64.zip")
                    }) {
                        if let Some(p) = get_pair(rt) {
                            urls.push(p);
                        }
                    }
                }
            }
        }
        if urls.is_empty() {
            if let Some(a) = assets
                .iter()
                .find(|a| {
                    let n = a.get("name").and_then(|s| s.as_str()).unwrap_or("");
                    n.contains("bin-win-vulkan-x64.zip") && !n.starts_with("cudart")
                })
                .or_else(|| {
                    assets.iter().find(|a| {
                        let n = a.get("name").and_then(|s| s.as_str()).unwrap_or("");
                        n.contains("bin-win-cpu-x64.zip") && !n.starts_with("cudart")
                    })
                })
            {
                if let Some(p) = get_pair(a) {
                    urls.push(p);
                }
            }
        }
    } else if cfg!(target_os = "macos") {
        if let Some(a) = assets.iter().find(|a| {
            let n = a.get("name").and_then(|s| s.as_str()).unwrap_or("");
            n.contains("bin-macos-arm64") && (n.ends_with(".zip") || n.ends_with(".tar.gz"))
        }) {
            if let Some(p) = get_pair(a) {
                urls.push(p);
            }
        }
    } else if let Some(a) = assets.iter().find(|a| {
        let n = a.get("name").and_then(|s| s.as_str()).unwrap_or("");
        n.contains("bin-ubuntu-x64") && (n.ends_with(".zip") || n.ends_with(".tar.gz"))
    }) {
        if let Some(p) = get_pair(a) {
            urls.push(p);
        }
    }

    urls
}

pub async fn test_local_engine(
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
) -> Result<Value> {
    let t0 = Instant::now();
    let msgs = vec![
        json!({"role": "system", "content": "Responda em português em apenas 1 frase curta e amigável confirmando que você está online localmente."}),
        json!({"role": "user", "content": "Oi Equinox, você está funcionando?"}),
    ];
    let resp = engine.chat(&cfg.local_engine, &msgs, None, 0.2, 120).await?;
    Ok(json!({
        "ok": true,
        "model": resp.model,
        "reply": resp.content.trim(),
        "latency_ms": t0.elapsed().as_millis() as u64,
    }))
}

/// N-M05 + H5: Returns `true` ONLY for the verified default local Ollama installation (`http://127.0.0.1:11434`,
/// `http://localhost:11434`, or `http://[::1]:11434`, with NO custom path prefix!) — NEVER for secondary
/// loopback aliases like `127.0.0.2:11434` or path-prefixed gateways like `127.0.0.1:11434/Team`!
pub(crate) fn is_default_ollama_installation_origin(origin_base: &str) -> bool {
    let Ok(u) = config::LocalEngineConfig::parse_http_endpoint_url(origin_base.trim_end_matches('/')) else {
        return false;
    };
    if !u.scheme().eq_ignore_ascii_case("http") || u.port_or_known_default() != Some(11434) {
        return false;
    }
    let trimmed_path = u.path().trim_end_matches('/');
    if !trimmed_path.is_empty() {
        return false;
    }
    let Some(host) = u.host_str() else {
        return false;
    };
    let h = host.trim_matches(|c| c == '[' || c == ']');
    h == "127.0.0.1" || h.eq_ignore_ascii_case("localhost") || h == "::1"
}

/// F-M06: Typed live `/api/tags` probe outcome distinguishing confirmed TCP refusal (`ConfirmedOffline`)
/// from HTTP 401/500, malformed JSON, read timeout, or other transport errors (`Error`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OllamaTagsProbe {
    Ready(Vec<String>),
    ConfirmedOffline,
    Error(String),
}

pub(crate) fn is_reqwest_confirmed_connection_refused(err: &reqwest::Error) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if let Some(io_err) = e.downcast_ref::<std::io::Error>() {
            if io_err.kind() == std::io::ErrorKind::ConnectionRefused {
                return true;
            }
        }
        cur = e.source();
    }
    false
}

/// F-M06: Typed live HTTP `/api/tags` inventory probe against `origin_base` (NO manifest fallback!).
/// Returns `ConfirmedOffline` ONLY on confirmed TCP `ConnectionRefused` (using bounded Windows-safe
/// loopback connect confirmation when `e.is_connect()`), and `Error(...)` on HTTP 401/500, malformed
/// JSON, missing `models` array, or timeouts!
pub(crate) async fn detect_ollama_models_probe(origin_base: &str) -> OllamaTagsProbe {
    let base = origin_base.trim_end_matches('/');
    let is_default_inst = is_default_ollama_installation_origin(base);
    if cfg!(test) && is_default_inst {
        return OllamaTagsProbe::Ready(Vec::new());
    }
    let client = match reqwest::Client::builder()
        .connect_timeout(Duration::from_millis(800))
        .timeout(Duration::from_millis(1500))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
    {
        Ok(c) => c,
        Err(e) => return OllamaTagsProbe::Error(e.to_string()),
    };
    let url = format!("{base}/api/tags");
    let resp = match client.get(&url).send().await {
        Ok(r) => r,
        Err(e) => {
            if is_reqwest_confirmed_connection_refused(&e) {
                return OllamaTagsProbe::ConfirmedOffline;
            }
            // On Windows, TCP SYN retries to an unbound loopback port take ~2055ms (exceeding the
            // 1500ms HTTP timeout). Confirm `ConnectionRefused` explicitly via bounded loopback TCP
            // connect ONLY when `e.is_connect()` (a live hanging server completes TCP connect in <5ms!).
            if e.is_connect() && LocalEngineManager::is_loopback_endpoint(base) {
                if let Ok(parsed) = config::LocalEngineConfig::parse_http_endpoint_url(base) {
                    if let (Some(host), Some(port)) = (parsed.host_str(), parsed.port_or_known_default()) {
                        let clean_host = host.trim_matches(|c| c == '[' || c == ']').to_string();
                        if let Ok(Err(io_err)) = tokio::time::timeout(
                            Duration::from_millis(3000),
                            tokio::net::TcpStream::connect((clean_host.as_str(), port)),
                        )
                        .await
                        {
                            if io_err.kind() == std::io::ErrorKind::ConnectionRefused {
                                return OllamaTagsProbe::ConfirmedOffline;
                            }
                        }
                    }
                }
            }
            return OllamaTagsProbe::Error(e.to_string());
        }
    };
    if !resp.status().is_success() {
        return OllamaTagsProbe::Error(format!("HTTP {} ao consultar {url}", resp.status()));
    }
    let bytes = match crate::llm::read_response_bytes_bounded(resp, 2 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => return OllamaTagsProbe::Error(e.to_string()),
    };
    let val: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => return OllamaTagsProbe::Error(format!("JSON inválido em {url}: {e}")),
    };
    let Some(arr) = val.get("models").and_then(|v| v.as_array()) else {
        return OllamaTagsProbe::Error("Resposta /api/tags sem lista `models`".to_string());
    };
    let mut found = Vec::new();
    for m in arr {
        // F-M06: Validate EVERY entry in `models` — malformed items like `{}` MUST return `Error`,
        // NEVER silently produce `Ready([])`!
        let Some(name) = m
            .as_object()
            .and_then(|o| o.get("name"))
            .and_then(|n| n.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return OllamaTagsProbe::Error(
                "Resposta /api/tags contém item inválido sem campo `name` não-vazio.".to_string(),
            );
        };
        let s = name.to_string();
        if !found.contains(&s) {
            found.push(s);
        }
    }
    found.sort();
    OllamaTagsProbe::Ready(found)
}

/// N-M05 + F-M06: Strictly live HTTP `/api/tags` inventory query against `origin_base` (NO local
/// filesystem manifest fallback!) — used for mandatory post-pull confirmation!
pub(crate) async fn detect_ollama_models_live_http(origin_base: &str) -> Result<Vec<String>> {
    match detect_ollama_models_probe(origin_base).await {
        OllamaTagsProbe::Ready(models) => Ok(models),
        OllamaTagsProbe::ConfirmedOffline => {
            Err(anyhow!("Servidor Ollama em `{origin_base}` está offline (conexão recusada)."))
        }
        OllamaTagsProbe::Error(msg) => Err(anyhow!("{msg}")),
    }
}

fn resolve_ollama_models_from_probe(origin_base: &str, probe: OllamaTagsProbe) -> Vec<String> {
    let base = origin_base.trim_end_matches('/');
    match probe {
        OllamaTagsProbe::Ready(live) => live,
        // F-M06: HTTP 401/500, malformed JSON, or transport timeout MUST NEVER fall back to stale
        // filesystem manifests!
        OllamaTagsProbe::Error(_) => Vec::new(),
        OllamaTagsProbe::ConfirmedOffline => {
            let mut found: Vec<String> = Vec::new();
            let is_default_inst = is_default_ollama_installation_origin(base);
            if is_default_inst && !cfg!(test) {
                if let Some(home) = dirs::home_dir() {
                    let lib_dir = home
                        .join(".ollama")
                        .join("models")
                        .join("manifests")
                        .join("registry.ollama.ai")
                        .join("library");
                    if let Ok(models) = std::fs::read_dir(&lib_dir) {
                        for model_entry in models.flatten() {
                            if !model_entry.path().is_dir() {
                                continue;
                            }
                            let model_name = model_entry.file_name().to_string_lossy().to_string();
                            if let Ok(tags) = std::fs::read_dir(model_entry.path()) {
                                for tag_entry in tags.flatten() {
                                    if tag_entry.path().is_file() {
                                        let tag = tag_entry.file_name().to_string_lossy().to_string();
                                        let full = format!("{model_name}:{tag}");
                                        if !found.contains(&full) {
                                            found.push(full);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            found.sort();
            found
        }
    }
}

/// M-06 + H-06 + L-05 + N-M05 + M7 + F-M06: Authoritative live HTTP `/api/tags` inventory lookup
/// with advisory filesystem manifest fallback ONLY on `OllamaTagsProbe::ConfirmedOffline` for the
/// canonical default local Ollama daemon (NEVER on HTTP 401/500/parse errors!).
pub(crate) async fn detect_ollama_models_at(origin_base: &str) -> Vec<String> {
    let base = origin_base.trim_end_matches('/');
    let probe = detect_ollama_models_probe(base).await;
    resolve_ollama_models_from_probe(base, probe)
}

fn claude_desktop_config_path() -> Option<PathBuf> {
    if cfg!(windows) {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .map(|p| p.join("Claude").join("claude_desktop_config.json"))
    } else if cfg!(target_os = "macos") {
        dirs::home_dir().map(|h| {
            h.join("Library")
                .join("Application Support")
                .join("Claude")
                .join("claude_desktop_config.json")
        })
    } else {
        dirs::home_dir().map(|h| h.join(".config").join("Claude").join("claude_desktop_config.json"))
    }
}

pub fn connect_claude_desktop(exe: &str) -> Result<bool> {
    let Some(path) = claude_desktop_config_path() else {
        return Ok(false);
    };
    let Some(parent) = path.parent() else {
        return Ok(false);
    };
    if !parent.exists() {
        return Ok(false);
    }
    upsert_json_mcp_server(&path, exe)?;
    Ok(true)
}

fn check_claude_connected(home: &PathBuf) -> bool {
    let mut candidates = vec![
        home.join(".claude.json"),
        home.join(".claude").join("settings.json"),
    ];
    if let Some(desktop) = claude_desktop_config_path() {
        candidates.push(desktop);
    }
    for p in candidates {
        if check_json_has_equinox(&p) {
            return true;
        }
    }
    false
}

fn check_codex_connected(home: &PathBuf) -> bool {
    let p = home.join(".codex").join("config.toml");
    std::fs::read_to_string(p)
        .map(|s| s.contains("[mcp_servers.equinox]"))
        .unwrap_or(false)
}

fn check_json_has_equinox(path: &PathBuf) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .map(|v| {
            v.pointer("/mcpServers/equinox").is_some()
                || v.to_string().contains("\"equinox\"")
        })
        .unwrap_or(false)
}

const PROTOCOL_BEGIN: &str = "<!-- EQUINOX:BEGIN -->";
const PROTOCOL_END: &str = "<!-- EQUINOX:END -->";
const TERSE_BEGIN: &str = "<!-- EQUINOX:TERSE:BEGIN -->";
const TERSE_END: &str = "<!-- EQUINOX:TERSE:END -->";
const RULES_BEGIN: &str = "<!-- EQUINOX:RULES:BEGIN -->";
const RULES_END: &str = "<!-- EQUINOX:RULES:END -->";

pub fn terse_mode_block(mode: &str) -> Option<&'static str> {
    match mode {
        "direct" => Some(
            r#"<!-- EQUINOX:TERSE:BEGIN -->
## Modo Direto (Economia de Saída — Equinox)
- Corte 40–60% do volume de resposta sem perder precisão técnica: sem saudações, sem repetir a pergunta, sem encerramentos genéricos ("Espero ter ajudado!").
- Vá direto ao código, diagnóstico ou bullets objetivos com `arquivo:linha`.
<!-- EQUINOX:TERSE:END -->"#,
        ),
        "ultra" => Some(
            r#"<!-- EQUINOX:TERSE:BEGIN -->
## Modo Ultra-Enxuto / Caveman (Economia Máxima de Saída — Equinox)
- Comunique-se em estilo telegráfico de altíssima densidade (-65% tokens de output): zero prosa, zero rodeios, zero explicações óbvias.
- Responda apenas com: causa em 1 linha, diff/código exato, comando de teste e status final. Mantenha 100% da exatidão técnica.
<!-- EQUINOX:TERSE:END -->"#,
        ),
        _ => None,
    }
}

pub async fn set_terse_mode(
    mode: &str,
    cfg_lock: &Arc<RwLock<EquinoxConfig>>,
    db: &Db,
    tx: &broadcast::Sender<String>,
) -> Result<Value> {
    set_terse_mode_with_protocol_files(mode, cfg_lock, db, tx, protocol_target_files()).await
}

async fn set_terse_mode_with_protocol_files(
    mode: &str,
    cfg_lock: &Arc<RwLock<EquinoxConfig>>,
    db: &Db,
    tx: &broadcast::Sender<String>,
    protocol_files: Vec<PathBuf>,
) -> Result<Value> {
    let normalized = match mode.trim().to_ascii_lowercase().as_str() {
        "off" | "normal" | "desligado" => "off",
        "ultra" | "caveman" | "max" => "ultra",
        _ => "direct",
    };
    {
        let mut cfg = cfg_lock.write().await;
        cfg.mutate_locked(|c| {
            c.routing.terse_mode = normalized.to_string();
            Ok(())
        })?;
        // L20-02 + L21-01: Advance publication epoch atomically under the write lock while clearing
        // inner + warm economics caches so an in-flight older economics scan can NEVER repopulate
        // `economics:30` with a stale terse-mode activation recommendation!
        EquinoxConfig::invalidate_quota_caches();
    }

    let maybe_block = terse_mode_block(normalized);
    let mut touched = 0usize;
    for path in protocol_files {
        if let Some(parent) = path.parent() {
            if maybe_block.is_none() && !path.exists() {
                continue;
            }
            let _ = std::fs::create_dir_all(parent);
        }
        let existing = std::fs::read_to_string(&path).unwrap_or_default();
        let cleaned = strip_named_fenced_block(&existing, TERSE_BEGIN, TERSE_END);
        let updated = if let Some(b) = maybe_block {
            if cleaned.trim().is_empty() {
                format!("{b}\n")
            } else {
                format!("{}\n\n{}\n", cleaned.trim_end(), b)
            }
        } else if cleaned.trim().is_empty() {
            String::new()
        } else {
            format!("{}\n", cleaned.trim_end())
        };
        let _ = std::fs::write(&path, updated);
        touched += 1;
    }

    let message = match normalized {
        "ultra" => format!("Modo Ultra-Enxuto (Caveman) ativado nas {touched} IAs (-60% tokens de saída)."),
        "direct" => format!("Modo Direto ativado nas {touched} IAs (-40% tokens de saída sem perder clareza)."),
        _ => "Modo Direto desativado — respostas voltam ao estilo padrão.".to_string(),
    };
    let _ = db.log_event("kaizen", "equinox", "Modo de concisão atualizado", &message, 0, 0);
    bump_setup_revision();
    let _ = tx.send(json!({"type": "setup_updated", "data": {"terse_mode": normalized}}).to_string());
    Ok(json!({ "ok": true, "terse_mode": normalized, "message": message }))
}

fn strip_named_fenced_block(content: &str, begin: &str, end: &str) -> String {
    if let (Some(s), Some(e)) = (content.find(begin), content.find(end)) {
        if e >= s {
            let after = e + end.len();
            let before = content[..s].trim_end();
            let rest = content[after..].trim_start();
            return match (before.is_empty(), rest.is_empty()) {
                (true, true) => String::new(),
                (true, false) => rest.to_string(),
                (false, true) => before.to_string(),
                (false, false) => format!("{before}\n\n{rest}"),
            };
        }
    }
    content.to_string()
}

fn equinox_protocol_block(offload_mode: &str) -> &'static str {
    if offload_mode == "maximum" {
        r#"<!-- EQUINOX:BEGIN -->
## Equinox Shared Hub — Arquitetura Híbrida Inteligente + Kaizen (v3.0)
Você está conectado ao hub local **Equinox** compartilhado entre **Claude, Codex, Gemini e a GPU local gratuita**. Use cada motor onde ele tem **maior ROI e >85% de acerto**:

1. **Comece com contexto compartilhado:** Chame `equinox_get_context` no Turno 1 para herdar decisões, leases ativos, recados de outras IAs e handoffs recentes.
2. **Economia de tokens (GRÁTIS):**
   - **Compressão local (`equinox_compress_context`):** Antes de ler logs gigantes, diffs longos ou arquivos de 600+ linhas, comprima na GPU local (~400 tokens vs 5k–30k).
   - **Saída CLI enxuta (`equinox_run_filtered`):** Para `git status/diff`, `cargo test`, `vitest`/`pytest`, prefira `equinox_run_filtered` (corta ruído em 60–90% mantendo 100% dos erros).
3. **Roteamento de Execução (`equinox_offload_task`):**
   - **GPU Local GRÁTIS (`target_engine="local"`):** Use APENAS para **1 micro-fatia atômica por vez (1–2 arquivos, <=450 linhas, spec <=2.800 chars)**: testes unitários, i18n JSON, mocks ou helpers. Mantenha `wait=true` (retorna pronto em 1 chamada, SLA máximo de 150s, fila máx. 2). **NUNCA empilhe 3+ jobs locais nem crie timers/loops de polling** — se falhar, fila estiver ocupada ou passar de 1 poll (`equinox_work_order_status`), **conclua direto no frontier sem reenviar**.
   - **Coding Pesado / Arquivos >450 linhas / Lógica Complexa:** Edite **diretamente no frontier** OU delegue para outra assinatura paga (`target_engine="codex"` ou `"gemini"`).
   - **Zero atrito de worktree:** omita `use_worktree` e aplique worktrees isolados com `equinox_apply_work_order`.
4. **Trabalho em paralelo sem conflito:** Reserve arquivos compartilhados via `equinox_lease_files` quando outra IA estiver ativa no mesmo repo, deixe avisos via `equinox_agent_send`, e feche marcos relevantes com `equinox_memory_save(kind="handoff", ...)` ou `equinox_handoff_session`.
<!-- EQUINOX:END -->"#
    } else {
        r#"<!-- EQUINOX:BEGIN -->
## Equinox Shared Hub — Arquitetura Híbrida Equilibrada (v3.0)
Você está conectado ao hub local **Equinox** compartilhado entre **Claude, Codex, Gemini e a GPU local gratuita**:

1. **Contexto compartilhado:** Chame `equinox_get_context` no Turno 1 para herdar decisões, leases ativos e handoffs recentes.
2. **Compressão & filtro gratuito:** Use `equinox_compress_context` para logs/arquivos longos e `equinox_run_filtered` para outputs verbosos de testes/git.
3. **Offload inteligente (`equinox_offload_task`):**
   - **GPU local grátis (`target_engine="local"`):** 1 micro-fatia atômica por vez (1–2 arquivos <=450 linhas: testes, i18n, mocks, helpers) com `wait=true`. **Nunca empilhe 3+ jobs nem use timers de polling** — se falhar ou ficar na fila, faça direto no frontier.
   - **Edição complexa / arquivos >450 linhas:** edite direto no frontier ou delegue via `target_engine="codex"` / `"gemini"`.
   - Omita `use_worktree`, acompanhe com no máximo 1 `equinox_work_order_status(wait_secs=35)` e aplique worktrees isolados com `equinox_apply_work_order`.
4. **Handoff limpo:** Salve 2–4 linhas em `equinox_memory_save(kind="handoff", ...)` ao encerrar marcos importantes.
<!-- EQUINOX:END -->"#
    }
}

const OFFLOAD_SKILL_MD: &str = r#"---
name: offload
description: Delegate the current coding, testing, or refactoring work immediately to Equinox's free local GPU worker (Harness²) via equinox_offload_task, then review diffs and apply cleanly.
---

# /offload — Delegar Execução para a GPU Local (Equinox Harness²)

O usuário acionou `/offload`. Atue como Arquiteto e Revisor e envie micro-fatias cirúrgicas para a GPU local gratuita via MCP `equinox`:

1. **Planeje micro-fatias atômicas (1–2 arquivos, <=450 linhas, spec <=2.800 chars):**
   - Inclua caminhos exatos dos arquivos, faixas de linha aproximadas, critérios de aceitação e comando `verify_cmd`.
2. **Dispare no PC local com `equinox_offload_task`:**
   - **Omita `use_worktree`** e mantenha **`wait: true`** (espera até 85s e já devolve o diff completo em 1 única chamada).
   - **NUNCA empilhe 3+ Work Orders locais ao mesmo tempo e NUNCA crie timers/sleeps para ficar sondando.** A fila local rejeita excesso em 5ms e tem SLA duro de 150s.
   - Se uma fatia for grande (>450 linhas) ou o worker local falhar/expirar, **conclua direto no frontier** ou delegue para outra assinatura (`target_engine: "codex"` ou `"gemini"`) sem reenviar a mesma spec para a GPU local.
3. **Acompanhe, revise e aplique:**
   - Se o Work Order retornar ainda em andamento, faça **no máximo 1 chamada** `equinox_work_order_status(work_order_id=..., wait_secs=45)`.
   - Revise o `git_diff` e o `verify_output`. Se rodou em worktree isolado, aplique com `equinox_apply_work_order(work_order_id=...)`.
4. **Feche com handoff:**
   - Salve um resumo curto (2–4 linhas) em `equinox_memory_save(kind="handoff", ...)` reportando Work Orders concluídos, testes e economia de tokens.
"#;

fn offload_skill_paths() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return vec![];
    };
    vec![
        home.join(".agents").join("skills").join("offload").join("SKILL.md"),
        home.join(".gemini").join("config").join("skills").join("offload").join("SKILL.md"),
        home.join(".claude").join("commands").join("offload.md"),
        home.join(".claude").join("skills").join("offload").join("SKILL.md"),
        home.join(".codex").join("skills").join("offload").join("SKILL.md"),
    ]
}

pub fn check_offload_skill_installed() -> bool {
    let paths = offload_skill_paths();
    !paths.is_empty() && paths.iter().any(|p| p.is_file())
}

pub fn sync_offload_skill(enabled: bool) -> Result<usize> {
    let mut touched = 0usize;
    for path in offload_skill_paths() {
        if enabled {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, OFFLOAD_SKILL_MD)?;
            touched += 1;
        } else if path.is_file() {
            let _ = std::fs::remove_file(&path);
            touched += 1;
        }
    }
    Ok(touched)
}

fn protocol_target_files() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return vec![];
    };
    vec![
        home.join(".claude").join("CLAUDE.md"),
        home.join(".codex").join("AGENTS.md"),
        home.join(".gemini").join("GEMINI.md"),
    ]
}

pub fn check_protocols_synced() -> bool {
    let files = protocol_target_files();
    !files.is_empty()
        && files.iter().any(|p| {
            std::fs::read_to_string(p)
                .map(|s| s.contains(PROTOCOL_BEGIN))
                .unwrap_or(false)
        })
}

pub fn set_provider_protocols(
    enabled: bool,
    offload_mode: &str,
    db: &Db,
    tx: &broadcast::Sender<String>,
) -> Result<String> {
    let block = equinox_protocol_block(offload_mode);
    let mut touched = 0usize;
    let write_res: Result<()> = (|| {
        for path in protocol_target_files() {
            if let Some(parent) = path.parent() {
                if !enabled && !path.exists() {
                    continue;
                }
                std::fs::create_dir_all(parent)?;
            }
            let existing = if path.exists() {
                let raw = std::fs::read_to_string(&path)?;
                let bak = path.with_extension("md.equinox.bak");
                if !bak.exists() {
                    let _ = std::fs::write(&bak, &raw);
                }
                raw
            } else {
                String::new()
            };

            let cleaned = strip_fenced_block(&existing);
            let updated = if enabled {
                if cleaned.trim().is_empty() {
                    format!("{block}\n")
                } else {
                    format!("{}\n\n{}\n", cleaned.trim_end(), block)
                }
            } else if cleaned.trim().is_empty() {
                String::new()
            } else {
                format!("{}\n", cleaned.trim_end())
            };

            std::fs::write(&path, updated)?;
            touched += 1;
        }
        Ok(())
    })();
    if let Err(e) = write_res {
        if touched > 0 {
            bump_setup_revision();
        }
        return Err(e);
    }

    let skills_touched = sync_offload_skill(enabled).unwrap_or(0);

    let msg = if enabled {
        let mode_label = if offload_mode == "maximum" {
            "Economia Máxima"
        } else {
            "Equilibrado"
        };
        format!(
            "Instruções ({mode_label}) + atalho /offload ativados para Claude, Codex e Gemini ({touched} regras, {skills_touched} skills)."
        )
    } else {
        "Instruções automáticas e atalho /offload removidos das IAs.".to_string()
    };
    let _ = db.log_event("mcp_call", "equinox", "Protocolo de delegação atualizado", &msg, 0, 0);
    bump_setup_revision();
    let _ = tx.send(json!({"type": "setup_updated", "data": {"protocols": enabled, "offload_mode": offload_mode}}).to_string());
    Ok(msg)
}

pub async fn set_offload_mode(
    mode: &str,
    cfg_lock: &Arc<RwLock<EquinoxConfig>>,
    db: &Db,
    tx: &broadcast::Sender<String>,
) -> Result<Value> {
    let normalized = match mode.trim().to_ascii_lowercase().as_str() {
        "maximum" | "max" | "maximo" => "maximum",
        "balanced" | "equilibrado" | "auto" => "balanced",
        other => return Err(anyhow!("Modo de economia inválido: {other}")),
    };
    {
        let mut cfg = cfg_lock.write().await;
        cfg.mutate_locked(|c| {
            c.routing.offload_mode = normalized.to_string();
            Ok(())
        })?;
        // C19-M02: Advance setup revision immediately after config commit (even if protocol sync fails!).
        bump_setup_revision();
    }
    let sync_msg = set_provider_protocols(true, normalized, db, tx)?;
    let friendly = if normalized == "maximum" {
        "Modo Economia Máxima ativado: suas IAs vão mandar praticamente todo código e teste pro PC local!"
    } else {
        "Modo Equilibrado ativado: arquitetura no frontier e testes/lotes/refatorações no PC local."
    };
    Ok(json!({
        "ok": true,
        "mode": normalized,
        "message": friendly,
        "detail": sync_msg
    }))
}

fn format_hook_command(exe: &str, event: &str, provider: &str) -> String {
    let clean = exe.replace('\\', "/");
    let exe_part = if clean.contains(' ') {
        format!("\"{clean}\"")
    } else {
        clean
    };
    format!("{exe_part} hook {event} --provider {provider}")
}

fn is_equinox_hook_entry(val: &Value) -> bool {
    if let Some(cmd) = val.get("command").and_then(|v| v.as_str()) {
        let lower = cmd.to_ascii_lowercase();
        if lower.contains("equinox") && lower.contains(" hook ") {
            return true;
        }
    }
    if let Some(hooks) = val.get("hooks").and_then(|v| v.as_array()) {
        return hooks.iter().any(is_equinox_hook_entry);
    }
    false
}

/// Atomic write-once pristine backup using `OpenOptions::create_new(true)`.
/// Guarantees a 2nd/3rd run NEVER overwrites the original pre-Equinox baseline AND fails closed if backup write fails.
fn pristine_backup_path(path: &std::path::Path) -> PathBuf {
    let mut bak_name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    bak_name.push(".equinox.orig.bak");
    path.with_file_name(bak_name)
}

fn pristine_absent_marker_path(path: &std::path::Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".equinox.absent");
    path.with_file_name(name)
}

fn installed_manifest_path(path: &std::path::Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".equinox.installed.json");
    path.with_file_name(name)
}

fn record_installed_manifest(path: &std::path::Path, exe: &str) -> Result<()> {
    let manifest = installed_manifest_path(path);
    let body = json!({ "command": exe, "args": ["mcp"] }).to_string();
    atomic_write_text(&manifest, &body)
}

/// Safely backfills `.equinox.installed.json` for pre-existing Equinox registrations
/// ONLY when the file exists, has no manifest yet, and its `equinox` MCP entry strictly matches
/// the exact running `exe` with `args = ["mcp"]` and ZERO extra user keys.
fn backfill_installed_manifest_if_exact(path: &std::path::Path, exe: &str) -> bool {
    if !path.is_file() || installed_manifest_path(path).exists() {
        return false;
    }
    let Ok(raw) = std::fs::read_to_string(path) else {
        return false;
    };
    let is_exact = if path.extension().and_then(|s| s.to_str()) == Some("toml") {
        raw.parse::<toml_edit::DocumentMut>()
            .ok()
            .and_then(|doc| {
                doc.get("mcp_servers")
                    .and_then(|v| v.as_table_like())
                    .and_then(|t| t.get("equinox"))
                    .map(|item| is_standard_equinox_toml_entry(item, Some(exe)))
            })
            .unwrap_or(false)
    } else {
        serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|root| {
                root.get("mcpServers")
                    .and_then(|v| v.as_object())
                    .and_then(|m| m.get("equinox"))
                    .map(|entry| is_standard_equinox_json_entry(entry, Some(exe)))
            })
            .unwrap_or(false)
    };
    if !is_exact {
        return false;
    }
    record_installed_manifest(path, exe).is_ok()
}

fn read_installed_manifest_command(path: &std::path::Path) -> Option<String> {
    let raw = std::fs::read_to_string(installed_manifest_path(path)).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    val.get("command").and_then(|v| v.as_str()).map(String::from)
}

fn norm_cmd_path(raw: &str) -> String {
    raw.trim().replace('\\', "/").to_ascii_lowercase()
}

fn is_exact_equinox_binary_cmd(cmd: &str, expected_exe: Option<&str>) -> bool {
    if let Some(exp) = expected_exe {
        return norm_cmd_path(cmd) == norm_cmd_path(exp);
    }
    // Fallback when no manifest exists: accept ONLY exact binary filename `equinox` or `equinox.exe`
    // (NEVER custom wrapper scripts like `/opt/custom-equinox-wrapper`!).
    let norm = cmd.trim().replace('\\', "/");
    let fname = norm.rsplit('/').next().unwrap_or("");
    fname.eq_ignore_ascii_case("equinox") || fname.eq_ignore_ascii_case("equinox.exe")
}

/// Checks whether an existing JSON `mcpServers.equinox` entry is strictly Equinox-managed
/// (exact installed command/args and ZERO extra user-owned keys like `env` or custom flags).
fn is_standard_equinox_json_entry(entry: &Value, expected_exe: Option<&str>) -> bool {
    let Some(obj) = entry.as_object() else {
        return false;
    };
    if !obj.keys().all(|k| k == "command" || k == "args") {
        return false;
    }
    let cmd_ok = obj
        .get("command")
        .and_then(|v| v.as_str())
        .map(|s| is_exact_equinox_binary_cmd(s, expected_exe))
        .unwrap_or(false);
    let args_ok = obj
        .get("args")
        .and_then(|v| v.as_array())
        .map(|arr| arr.len() == 1 && arr[0].as_str() == Some("mcp"))
        .unwrap_or(false);
    cmd_ok && args_ok
}

fn is_standard_equinox_toml_entry(item: &toml_edit::Item, expected_exe: Option<&str>) -> bool {
    let Some(tbl) = item.as_table_like() else {
        return false;
    };
    if !tbl.iter().all(|(k, _)| k == "command" || k == "args") {
        return false;
    }
    let cmd_ok = tbl
        .get("command")
        .and_then(|v| v.as_str())
        .map(|s| is_exact_equinox_binary_cmd(s, expected_exe))
        .unwrap_or(false);
    let args_ok = tbl
        .get("args")
        .and_then(|v| v.as_array())
        .map(|arr| arr.len() == 1 && arr.get(0).and_then(|x| x.as_str()) == Some("mcp"))
        .unwrap_or(false);
    cmd_ok && args_ok
}

fn file_contains_equinox_registration(path: &std::path::Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return false;
    };
    if let Ok(root) = serde_json::from_str::<Value>(&raw) {
        if root
            .get("mcpServers")
            .and_then(|v| v.as_object())
            .map(|m| m.contains_key("equinox"))
            .unwrap_or(false)
        {
            return true;
        }
        return raw.to_ascii_lowercase().contains("equinox") && raw.contains("hook ");
    }
    if let Ok(doc) = raw.parse::<toml_edit::DocumentMut>() {
        return doc
            .get("mcp_servers")
            .and_then(|v| v.as_table_like())
            .map(|t| t.contains_key("equinox"))
            .unwrap_or(false);
    }
    false
}

/// Retires sidecar lifecycle markers (`.equinox.absent`, `.equinox.orig.bak`, and `.equinox.installed.json`)
/// after a clean uninstall/restore so future independent user configurations are never suppressed or overwritten.
fn retire_lifecycle_markers(path: &std::path::Path) {
    let _ = std::fs::remove_file(pristine_absent_marker_path(path));
    let _ = std::fs::remove_file(pristine_backup_path(path));
    let _ = std::fs::remove_file(installed_manifest_path(path));
}

/// Atomic, verified write-once pristine backup + generation-safe original-absence tracking.
/// - If the file did NOT exist before Equinox's install, retires any stale `.equinox.orig.bak` from an older
///   deleted config and writes `.equinox.absent` once so a 2nd install NEVER snapshots Equinox as original.
/// - If `.equinox.absent` exists on a file that no longer contains Equinox (user created a new independent config),
///   retires the stale marker and captures a fresh pristine backup.
fn backup_pristine_once(path: &std::path::Path) -> Result<Option<PathBuf>> {
    let absent_marker = pristine_absent_marker_path(path);
    let bak = pristine_backup_path(path);
    if !path.is_file() {
        // File does not exist right now — never keep a stale pre-deletion backup that could resurrect old entries!
        if bak.exists() {
            let _ = std::fs::remove_file(&bak);
        }
        if absent_marker.exists() {
            return Ok(None);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&absent_marker)
        {
            Ok(mut f) => {
                use std::io::Write;
                let _ = f.write_all(b"absent_before_equinox\n");
                let _ = f.sync_all();
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(anyhow!(
                    "Não foi possível gravar marcador de ausência {}: {e}",
                    absent_marker.display()
                ));
            }
        }
        return Ok(None);
    }
    if absent_marker.exists() {
        if file_contains_equinox_registration(path) {
            return Ok(None);
        }
        // Stale absence marker on a user-created file with no Equinox registration — retire it and take fresh backup!
        let _ = std::fs::remove_file(&absent_marker);
    }
    if bak.exists() {
        return Ok(Some(bak));
    }
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("Diretório pai inválido para {}", path.display()))?;
    let bytes = std::fs::read(path)
        .with_context(|| format!("Falha ao ler {} para backup original", path.display()))?;
    let tmp = parent.join(format!(".equinox.bak.tmp.{}", uuid::Uuid::new_v4().simple()));
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .with_context(|| format!("Falha ao criar arquivo temporário de backup {}", tmp.display()))?;
        if let Err(e) = f.write_all(&bytes).and_then(|_| f.sync_all()) {
            let _ = std::fs::remove_file(&tmp);
            return Err(anyhow!("Falha ao gravar backup em {}: {e}", tmp.display()));
        }
    }
    // Verify written size before atomic publish
    let written_len = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
    if written_len != bytes.len() as u64 {
        let _ = std::fs::remove_file(&tmp);
        return Err(anyhow!(
            "Verificação de integridade do backup falhou (esperado {} bytes, gravado {} bytes).",
            bytes.len(),
            written_len
        ));
    }
    match std::fs::hard_link(&tmp, &bak) {
        Ok(()) => {
            let _ = std::fs::remove_file(&tmp);
            Ok(Some(bak))
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = std::fs::remove_file(&tmp);
            Ok(Some(bak))
        }
        Err(_) => {
            // Fallback for filesystems without hard_link support: create_new + remove on partial error
            use std::io::Write;
            let _ = std::fs::remove_file(&tmp);
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&bak) {
                Ok(mut f) => {
                    if let Err(e) = f.write_all(&bytes).and_then(|_| f.sync_all()) {
                        let _ = std::fs::remove_file(&bak);
                        return Err(anyhow!("Falha ao gravar backup em {}: {e}", bak.display()));
                    }
                    Ok(Some(bak))
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(Some(bak)),
                Err(e) => Err(anyhow!(
                    "Não foi possível criar backup imutável {} ({e}). Operação abortada para proteger sua configuração.",
                    bak.display()
                )),
            }
        }
    }
}

fn atomic_write_text(path: &std::path::Path, content: &str) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("Diretório pai inválido para {}", path.display()))?;
    std::fs::create_dir_all(parent)?;
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config");
    let tmp = parent.join(format!(".{fname}.tmp.{}", uuid::Uuid::new_v4().simple()));
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        if let Err(e) = f.write_all(content.as_bytes()).and_then(|_| f.sync_all()) {
            let _ = std::fs::remove_file(&tmp);
            return Err(anyhow!(
                "Falha ao gravar e sincronizar arquivo temporário para {}: {e}",
                path.display()
            ));
        }
    }
    let mut last_err = None;
    for attempt in 0..3u64 {
        match std::fs::rename(&tmp, path) {
            Ok(()) => {
                last_err = None;
                break;
            }
            Err(e) if attempt < 2 && e.kind() == std::io::ErrorKind::PermissionDenied => {
                last_err = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(35 * (attempt + 1)));
            }
            Err(e) => {
                last_err = Some(e);
                break;
            }
        }
    }
    if let Some(e) = last_err {
        let _ = std::fs::remove_file(&tmp);
        return Err(anyhow!(
            "Falha ao substituir atomicamente {} (feche o arquivo se estiver aberto em outro editor; nenhum overwrite parcial foi feito): {e}",
            path.display()
        ));
    }
    Ok(())
}

/// Strictly parses, preserves comments/sections, and upserts `[mcp_servers.equinox]` in Codex TOML.
fn upsert_codex_mcp_toml(raw: &str, exe: &str) -> Result<String> {
    let mut doc = raw
        .parse::<toml_edit::DocumentMut>()
        .context("config.toml contém TOML inválido — operação abortada para proteger suas configurações do Codex.")?;
    if !doc.contains_key("mcp_servers") {
        let mut t = toml_edit::Table::new();
        t.set_implicit(true);
        doc["mcp_servers"] = toml_edit::Item::Table(t);
    }
    let servers = doc["mcp_servers"]
        .as_table_like_mut()
        .ok_or_else(|| anyhow!("`mcp_servers` em config.toml não é uma tabela válida — abortado."))?;
    // Preserve any user-added custom keys inside `[mcp_servers.equinox]` — BOTH standard tables AND inline tables!
    let mut eq = match servers.get("equinox") {
        Some(item) if item.as_table().is_some() => item.as_table().unwrap().clone(),
        Some(item) if item.as_inline_table().is_some() => {
            let mut tbl = toml_edit::Table::new();
            for (k, v) in item.as_inline_table().unwrap().iter() {
                tbl.insert(k, toml_edit::Item::Value(v.clone()));
            }
            tbl
        }
        _ => toml_edit::Table::new(),
    };
    eq["command"] = toml_edit::value(exe);
    let mut args = toml_edit::Array::new();
    args.push("mcp");
    eq["args"] = toml_edit::value(args);
    servers.insert("equinox", toml_edit::Item::Table(eq));
    Ok(doc.to_string())
}

/// Strictly removes ONLY `[mcp_servers.equinox]` (or restores a pre-existing original `[mcp_servers.equinox]`
/// from `orig_bak_raw` when `--restore` is requested), preserving 100% of unrelated sections & post-install user edits.
fn remove_or_restore_codex_mcp_toml(
    raw: &str,
    orig_bak_raw: Option<&str>,
    expected_exe: Option<&str>,
) -> Result<(String, bool, bool)> {
    let mut doc = raw
        .parse::<toml_edit::DocumentMut>()
        .context("config.toml contém TOML inválido — remoção abortada para proteger suas configurações.")?;

    // 3-way conflict protection BEFORE restore or removal:
    // if the user customized `[mcp_servers.equinox]` (added env/custom keys, wrapper command, or switched binary path), NEVER overwrite it!
    if let Some(existing) = doc
        .get("mcp_servers")
        .and_then(|s| s.as_table_like())
        .and_then(|t| t.get("equinox"))
    {
        if !is_standard_equinox_toml_entry(existing, expected_exe) {
            return Ok((doc.to_string(), false, false));
        }
    }

    let orig_equinox_item = orig_bak_raw
        .and_then(|b| b.parse::<toml_edit::DocumentMut>().ok())
        .and_then(|d| {
            d.get("mcp_servers")
                .and_then(|s| s.as_table_like())
                .and_then(|t| t.get("equinox"))
                .cloned()
        });

    if let Some(orig_item) = orig_equinox_item {
        if !doc.contains_key("mcp_servers") {
            let mut t = toml_edit::Table::new();
            t.set_implicit(true);
            doc["mcp_servers"] = toml_edit::Item::Table(t);
        }
        if let Some(servers) = doc.get_mut("mcp_servers").and_then(|i| i.as_table_like_mut()) {
            servers.insert("equinox", orig_item);
            return Ok((doc.to_string(), true, true));
        }
    }

    let removed = if let Some(servers) = doc.get_mut("mcp_servers").and_then(|i| i.as_table_like_mut()) {
        servers.remove("equinox").is_some()
    } else {
        false
    };
    if removed {
        let empty = doc
            .get("mcp_servers")
            .and_then(|i| i.as_table_like())
            .map(|t| t.is_empty())
            .unwrap_or(false);
        if empty {
            doc.remove("mcp_servers");
        }
    }
    Ok((doc.to_string(), removed, false))
}

#[cfg(test)]
fn remove_codex_mcp_toml(raw: &str) -> Result<(String, bool)> {
    let (s, changed, _) = remove_or_restore_codex_mcp_toml(raw, None, None)?;
    Ok((s, changed))
}

/// Strictly validates & upserts `mcpServers.equinox` in any JSON MCP config file without wiping corrupt JSON.
fn upsert_json_mcp_server(path: &std::path::Path, exe: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    backup_pristine_once(path)?;
    let mut root: Value = if path.is_file() {
        let raw = std::fs::read_to_string(path)?;
        serde_json::from_str(&raw).with_context(|| {
            format!(
                "{} contém JSON inválido. Operação abortada para não apagar suas outras configurações.",
                path.display()
            )
        })?
    } else {
        json!({ "mcpServers": {} })
    };
    if !root.is_object() {
        return Err(anyhow!(
            "{} não possui um objeto JSON na raiz. Abortado para preservar sua configuração.",
            path.display()
        ));
    }
    match root.get("mcpServers") {
        None => {
            root["mcpServers"] = json!({});
        }
        Some(v) if !v.is_object() => {
            return Err(anyhow!(
                "Campo `mcpServers` em {} não é um objeto JSON válido — abortado para não sobrescrever dados.",
                path.display()
            ));
        }
        _ => {}
    }
    // Merge into existing `mcpServers.equinox` object if present so user-added keys (e.g. `env`) are NEVER wiped!
    let mut eq_obj = root["mcpServers"]
        .get("equinox")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    eq_obj.insert("command".to_string(), json!(exe));
    eq_obj.insert("args".to_string(), json!(["mcp"]));
    root["mcpServers"]["equinox"] = Value::Object(eq_obj);
    atomic_write_text(path, &serde_json::to_string_pretty(&root)?)?;
    record_installed_manifest(path, exe)?;
    Ok(())
}

fn remove_or_restore_json_mcp_server(
    path: &std::path::Path,
    restore_preexisting: bool,
) -> Result<(bool, bool)> {
    if !path.is_file() {
        retire_lifecycle_markers(path);
        return Ok((false, false));
    }
    let raw = std::fs::read_to_string(path)?;
    let mut root: Value = serde_json::from_str(&raw).with_context(|| {
        format!(
            "{} contém JSON inválido — remoção abortada para proteger suas configurações.",
            path.display()
        )
    })?;

    let expected_exe = read_installed_manifest_command(path);
    // 3-way conflict protection BEFORE restore or removal:
    // if user customized `mcpServers.equinox` (added `env`/flags or pointed to custom wrapper), NEVER overwrite!
    if let Some(existing) = root
        .get("mcpServers")
        .and_then(|v| v.as_object())
        .and_then(|m| m.get("equinox"))
    {
        if !is_standard_equinox_json_entry(existing, expected_exe.as_deref()) {
            return Ok((false, false));
        }
    }

    if restore_preexisting {
        let bak = pristine_backup_path(path);
        if let Ok(bak_raw) = std::fs::read_to_string(&bak) {
            if let Ok(bak_root) = serde_json::from_str::<Value>(&bak_raw) {
                if let Some(orig_eq) = bak_root
                    .get("mcpServers")
                    .and_then(|v| v.as_object())
                    .and_then(|m| m.get("equinox"))
                    .cloned()
                {
                    if let Some(servers) = root.get_mut("mcpServers").and_then(|v| v.as_object_mut()) {
                        servers.insert("equinox".to_string(), orig_eq);
                        atomic_write_text(path, &serde_json::to_string_pretty(&root)?)?;
                        retire_lifecycle_markers(path);
                        return Ok((true, true));
                    }
                }
            }
        }
    }

    let removed = if let Some(servers) = root.get_mut("mcpServers").and_then(|v| v.as_object_mut()) {
        servers.remove("equinox").is_some()
    } else {
        false
    };
    if removed {
        atomic_write_text(path, &serde_json::to_string_pretty(&root)?)?;
        retire_lifecycle_markers(path);
    }
    Ok((removed, false))
}

fn sync_gemini_hooks_at(path: &std::path::Path, enabled: bool, exe: &str) -> Result<bool> {
    if !enabled && !path.exists() {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    backup_pristine_once(path)?;

    let mut root: Value = if path.is_file() {
        let raw = std::fs::read_to_string(path)?;
        serde_json::from_str(&raw).with_context(|| {
            format!(
                "JSON inválido em {} — sincronização de hooks abortada para proteger sua configuração.",
                path.display()
            )
        })?
    } else {
        json!({})
    };
    if !root.is_object() {
        return Err(anyhow!("{} não é um objeto JSON.", path.display()));
    }
    let obj = root.as_object_mut().unwrap();
    if enabled {
        obj.insert(
            "equinox-offload-guard".to_string(),
            json!({
                "enabled": true,
                "PreToolUse": [
                    {
                        "matcher": "write_file|edit_file|write_to_file|replace_file_content|multi_replace_file_content",
                        "hooks": [
                            {
                                "type": "command",
                                "command": format_hook_command(exe, "pre-tool", "gemini"),
                                "timeout": 5
                            }
                        ]
                    }
                ],
                "PreInvocation": [
                    {
                        "type": "command",
                        "command": format_hook_command(exe, "pre-invocation", "gemini"),
                        "timeout": 5
                    }
                ],
                "SessionStart": [
                    {
                        "type": "command",
                        "command": format_hook_command(exe, "session-start", "gemini"),
                        "timeout": 5
                    }
                ]
            }),
        );
    } else {
        obj.remove("equinox-offload-guard");
    }
    atomic_write_text(path, &serde_json::to_string_pretty(&root)?)?;
    Ok(true)
}

fn merge_hook_event_group(
    hooks_obj: &mut serde_json::Map<String, Value>,
    event_key: &str,
    new_group: Option<Value>,
) {
    let mut list: Vec<Value> = Vec::new();
    for entry in hooks_obj
        .get(event_key)
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
    {
        // Preserve unrelated sibling hooks inside mixed hook groups!
        if let Some(sub) = entry.get("hooks").and_then(|v| v.as_array()) {
            let kept: Vec<Value> = sub
                .iter()
                .filter(|h| !is_equinox_hook_entry(h))
                .cloned()
                .collect();
            if !kept.is_empty() {
                let mut cloned = entry.clone();
                if let Some(obj) = cloned.as_object_mut() {
                    obj.insert("hooks".to_string(), Value::Array(kept));
                }
                list.push(cloned);
            }
        } else if !is_equinox_hook_entry(&entry) {
            list.push(entry);
        }
    }

    if let Some(group) = new_group {
        list.push(group);
    }

    if list.is_empty() {
        hooks_obj.remove(event_key);
    } else {
        hooks_obj.insert(event_key.to_string(), Value::Array(list));
    }
}

fn sync_claude_hooks_at(path: &std::path::Path, enabled: bool, exe: &str) -> Result<bool> {
    if !enabled && !path.exists() {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    backup_pristine_once(path)?;

    let mut root: Value = if path.is_file() {
        let raw = std::fs::read_to_string(path)?;
        serde_json::from_str(&raw).context("JSON inválido em ~/.claude/settings.json")?
    } else {
        json!({})
    };
    if !root.is_object() {
        return Err(anyhow!("~/.claude/settings.json não é um objeto JSON."));
    }

    let root_obj = root.as_object_mut().unwrap();
    if !root_obj.get("hooks").map(|v| v.is_object()).unwrap_or(false) {
        if !enabled {
            return Ok(false);
        }
        root_obj.insert("hooks".to_string(), json!({}));
    }
    let hooks_obj = root_obj.get_mut("hooks").and_then(|v| v.as_object_mut()).unwrap();

    merge_hook_event_group(
        hooks_obj,
        "PreToolUse",
        enabled.then(|| {
            json!({
                "matcher": "Write|Edit|MultiEdit|Bash|Read|Agent",
                "hooks": [
                    {
                        "type": "command",
                        "command": format_hook_command(exe, "pre-tool", "claude"),
                        "timeout": 5
                    }
                ]
            })
        }),
    );
    merge_hook_event_group(
        hooks_obj,
        "SessionStart",
        enabled.then(|| {
            json!({
                "matcher": "startup|resume|compact",
                "hooks": [
                    {
                        "type": "command",
                        "command": format_hook_command(exe, "session-start", "claude"),
                        "timeout": 5
                    }
                ]
            })
        }),
    );
    merge_hook_event_group(
        hooks_obj,
        "UserPromptSubmit",
        enabled.then(|| {
            json!({
                "hooks": [
                    {
                        "type": "command",
                        "command": format_hook_command(exe, "user-prompt", "claude"),
                        "timeout": 5
                    }
                ]
            })
        }),
    );

    if hooks_obj.is_empty() {
        root_obj.remove("hooks");
    }

    atomic_write_text(path, &serde_json::to_string_pretty(&root)?)?;
    Ok(true)
}

fn sync_codex_hooks_at(path: &std::path::Path, enabled: bool, exe: &str) -> Result<bool> {
    if !enabled && !path.exists() {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    backup_pristine_once(path)?;

    let mut root: Value = if path.is_file() {
        let raw = std::fs::read_to_string(path)?;
        serde_json::from_str(&raw).with_context(|| {
            format!(
                "JSON inválido em {} — sincronização de hooks abortada para proteger sua configuração.",
                path.display()
            )
        })?
    } else {
        json!({ "hooks": {} })
    };
    if !root.is_object() {
        return Err(anyhow!("{} não é um objeto JSON.", path.display()));
    }
    let root_obj = root.as_object_mut().unwrap();
    if !root_obj.get("hooks").map(|v| v.is_object()).unwrap_or(false) {
        root_obj.insert("hooks".to_string(), json!({}));
    }
    let hooks_obj = root_obj.get_mut("hooks").and_then(|v| v.as_object_mut()).unwrap();

    merge_hook_event_group(
        hooks_obj,
        "PreToolUse",
        enabled.then(|| {
            json!({
                "matcher": "exec|Bash|apply_patch|Write|Edit|MultiEdit|write_file|edit_file",
                "hooks": [
                    {
                        "type": "command",
                        "command": format_hook_command(exe, "pre-tool", "codex"),
                        "timeout": 5
                    }
                ]
            })
        }),
    );
    merge_hook_event_group(
        hooks_obj,
        "SessionStart",
        enabled.then(|| {
            json!({
                "matcher": "startup|resume",
                "hooks": [
                    {
                        "type": "command",
                        "command": format_hook_command(exe, "session-start", "codex"),
                        "timeout": 5
                    }
                ]
            })
        }),
    );
    merge_hook_event_group(
        hooks_obj,
        "UserPromptSubmit",
        enabled.then(|| {
            json!({
                "hooks": [
                    {
                        "type": "command",
                        "command": format_hook_command(exe, "user-prompt", "codex"),
                        "timeout": 5
                    }
                ]
            })
        }),
    );

    std::fs::write(path, serde_json::to_string_pretty(&root)?)?;
    Ok(true)
}

pub fn check_hooks_status() -> (bool, Vec<String>) {
    let Some(home) = dirs::home_dir() else {
        return (false, vec![]);
    };
    let mut active = Vec::new();

    let gemini_path = home.join(".gemini").join("config").join("hooks.json");
    if std::fs::read_to_string(&gemini_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("equinox-offload-guard").cloned())
        .map(|g| g.get("enabled").and_then(|b| b.as_bool()).unwrap_or(true))
        .unwrap_or(false)
    {
        active.push("gemini".to_string());
    }

    let claude_path = home.join(".claude").join("settings.json");
    if std::fs::read_to_string(&claude_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.pointer("/hooks/PreToolUse").cloned())
        .and_then(|arr| arr.as_array().cloned())
        .map(|arr| arr.iter().any(is_equinox_hook_entry))
        .unwrap_or(false)
    {
        active.push("claude".to_string());
    }

    let codex_path = home.join(".codex").join("hooks.json");
    if std::fs::read_to_string(&codex_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.pointer("/hooks/PreToolUse").cloned())
        .and_then(|arr| arr.as_array().cloned())
        .map(|arr| arr.iter().any(is_equinox_hook_entry))
        .unwrap_or(false)
    {
        active.push("codex".to_string());
    }

    let installed = !active.is_empty();
    (installed, active)
}

pub async fn set_hooks_enforcement(
    enabled: bool,
    cfg_lock: &Arc<RwLock<EquinoxConfig>>,
    db: &Db,
    tx: &broadcast::Sender<String>,
) -> Result<Value> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("Pasta do usuário não encontrada"))?;
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| "equinox".to_string());

    {
        let mut cfg = cfg_lock.write().await;
        cfg.mutate_locked(|c| {
            c.routing.enforce_hooks = enabled;
            Ok(())
        })?;
        // C19-M02: Advance setup revision immediately after config commit (even if hook sync fails!).
        bump_setup_revision();
    }

    let mut synced: Vec<&str> = Vec::new();
    let mut errors: Vec<String> = Vec::new();

    match sync_gemini_hooks_at(&home.join(".gemini").join("config").join("hooks.json"), enabled, &exe) {
        Ok(true) => synced.push("Antigravity/Gemini"),
        Ok(false) => {}
        Err(e) => errors.push(format!("Gemini: {e}")),
    }
    match sync_claude_hooks_at(&home.join(".claude").join("settings.json"), enabled, &exe) {
        Ok(true) => synced.push("Claude Code"),
        Ok(false) => {}
        Err(e) => errors.push(format!("Claude: {e}")),
    }
    match sync_codex_hooks_at(&home.join(".codex").join("hooks.json"), enabled, &exe) {
        Ok(true) => synced.push("Codex"),
        Ok(false) => {}
        Err(e) => errors.push(format!("Codex: {e}")),
    }

    if !errors.is_empty() && synced.is_empty() {
        bump_setup_revision();
        return Err(anyhow!("Falha ao configurar hooks: {}", errors.join(" | ")));
    }

    let (hooks_installed, hooks_providers) = check_hooks_status();
    let msg = if enabled {
        format!(
            "Hooks PreToolUse ativos em {} ({} IAs). Edições de código ≥ 8 linhas + RTK Bash + dicas de Compressor agora redirecionam automaticamente para sua IA local!",
            synced.join(", "),
            hooks_providers.len()
        )
    } else {
        "Hooks PreToolUse removidos de Claude, Codex e Antigravity (backups preservados).".to_string()
    };

    let _ = db.log_event("hook", "equinox", "Hooks PreToolUse atualizados", &msg, 0, 0);
    bump_setup_revision();
    let _ = tx.send(json!({"type": "setup_updated", "data": {"enforce_hooks": enabled, "hooks_providers": hooks_providers}}).to_string());

    Ok(json!({
        "ok": true,
        "enabled": enabled,
        "hooks_installed": hooks_installed,
        "hooks_providers": hooks_providers,
        "message": msg,
        "warnings": errors
    }))
}

fn strip_fenced_block(raw: &str) -> String {
    strip_fenced_markers(raw, PROTOCOL_BEGIN, PROTOCOL_END)
}

fn strip_fenced_markers(raw: &str, begin: &str, end_marker: &str) -> String {
    if let (Some(start), Some(end)) = (raw.find(begin), raw.find(end_marker)) {
        if end >= start {
            let before = raw[..start].trim_end();
            let after = raw[end + end_marker.len()..].trim_start();
            return match (before.is_empty(), after.is_empty()) {
                (true, true) => String::new(),
                (true, false) => after.to_string(),
                (false, true) => before.to_string(),
                (false, false) => format!("{before}\n\n{after}"),
            };
        }
    }
    raw.to_string()
}

/// Pillar 4 (SSOT Rule Hub): Synchronizes all enabled user & /insights rules into a compact
/// fenced section across ~/.claude/CLAUDE.md, ~/.codex/AGENTS.md, and ~/.gemini/GEMINI.md.
pub fn sync_ssot_rules_to_providers(db: &Db, tx: &broadcast::Sender<String>) -> Result<Value> {
    let rules = db.list_ssot_rules()?;
    let active: Vec<_> = rules.into_iter().filter(|r| r.enabled).collect();
    let block = build_ssot_rules_block(&active);
    let mut touched = 0usize;

    for path in protocol_target_files() {
        if block.is_empty() && !path.exists() {
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let existing = if path.exists() {
            backup_pristine_once(&path)?;
            std::fs::read_to_string(&path)?
        } else {
            String::new()
        };
        let cleaned = strip_fenced_markers(&existing, RULES_BEGIN, RULES_END);
        let updated = if block.is_empty() {
            if cleaned.trim().is_empty() {
                String::new()
            } else {
                format!("{}\n", cleaned.trim_end())
            }
        } else if cleaned.trim().is_empty() {
            format!("{block}\n")
        } else {
            format!("{}\n\n{}\n", cleaned.trim_end(), block)
        };
        std::fs::write(&path, updated)?;
        touched += 1;
    }

    let msg = format!(
        "{} regra(s) SSOT sincronizada(s) em Claude, Codex e Antigravity ({touched} arquivos).",
        active.len()
    );
    let _ = db.log_event("mcp_call", "equinox", "Regras SSOT sincronizadas", &msg, 0, 0);
    let _ = tx.send(json!({"type": "rules_updated", "data": {"active_count": active.len()}}).to_string());
    Ok(json!({
        "ok": true,
        "active_rules": active.len(),
        "files_synced": touched,
        "message": msg
    }))
}

fn build_ssot_rules_block(rules: &[crate::db::SsotRule]) -> String {
    if rules.is_empty() {
        return String::new();
    }
    let mut lines = vec![
        RULES_BEGIN.to_string(),
        "## Equinox Shared Rules (SSOT — Claude, Codex & Antigravity)".to_string(),
    ];
    for r in rules {
        let scope_tag = if r.scope == "global" {
            String::new()
        } else {
            format!("[{}] ", r.scope)
        };
        lines.push(format!("- **{scope_tag}{}:** {}", r.title, r.content));
    }
    lines.push(RULES_END.to_string());
    lines.join("\n")
}

pub fn is_autostart_enabled() -> bool {
    if cfg!(windows) {
        std::process::Command::new("reg")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v",
                "Equinox",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    } else if cfg!(target_os = "macos") {
        dirs::home_dir()
            .map(|h| h.join("Library/LaunchAgents/studio.outfight.equinox.plist").exists())
            .unwrap_or(false)
    } else {
        dirs::home_dir()
            .map(|h| h.join(".config/autostart/equinox.desktop").exists())
            .unwrap_or(false)
    }
}

pub fn set_autostart(enabled: bool) -> Result<String> {
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "equinox".to_string());

    if cfg!(windows) {
        if enabled {
            // Create silent VBS launcher so Windows never flashes a black console window on boot
            let vbs_path = create_windows_silent_launcher(&exe, false)?;
            let cmd_val = format!("wscript.exe \"{}\"", vbs_path.to_string_lossy());
            let out = std::process::Command::new("reg")
                .args([
                    "add",
                    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                    "/v",
                    "Equinox",
                    "/t",
                    "REG_SZ",
                    "/d",
                    &cmd_val,
                    "/f",
                ])
                .output()?;
            if !out.status.success() {
                return Err(anyhow!("Falha ao registrar inicialização no Windows."));
            }
            Ok("Equinox vai abrir silenciosamente (sem janela de terminal) junto com o Windows!".to_string())
        } else {
            let _ = std::process::Command::new("reg")
                .args([
                    "delete",
                    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                    "/v",
                    "Equinox",
                    "/f",
                ])
                .output();
            Ok("Inicialização automática com o Windows desativada.".to_string())
        }
    } else if cfg!(target_os = "macos") {
        let home = dirs::home_dir().ok_or_else(|| anyhow!("Home não encontrada"))?;
        let plist = home.join("Library/LaunchAgents/studio.outfight.equinox.plist");
        if enabled {
            if let Some(p) = plist.parent() {
                std::fs::create_dir_all(p)?;
            }
            let xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>studio.outfight.equinox</string>
  <key>ProgramArguments</key><array><string>{exe}</string><string>serve</string></array>
  <key>RunAtLoad</key><true/>
</dict></plist>"#
            );
            std::fs::write(&plist, xml)?;
            Ok("Equinox configurado para abrir ao iniciar o macOS!".to_string())
        } else {
            let _ = std::fs::remove_file(&plist);
            Ok("Inicialização automática desativada.".to_string())
        }
    } else {
        let home = dirs::home_dir().ok_or_else(|| anyhow!("Home não encontrada"))?;
        let desktop = home.join(".config/autostart/equinox.desktop");
        if enabled {
            if let Some(p) = desktop.parent() {
                std::fs::create_dir_all(p)?;
            }
            let content = format!(
                "[Desktop Entry]\nType=Application\nName=Equinox\nExec=\"{exe}\" serve\nHidden=false\nX-GNOME-Autostart-enabled=true\n"
            );
            std::fs::write(&desktop, content)?;
            Ok("Equinox configurado para iniciar junto com o Linux!".to_string())
        } else {
            let _ = std::fs::remove_file(&desktop);
            Ok("Inicialização automática desativada.".to_string())
        }
    }
    .map(|msg| {
        bump_setup_revision();
        msg
    })
}

async fn set_job_progress_owned(
    job: &Arc<RwLock<InstallJobState>>,
    tx: &broadcast::Sender<String>,
    owner_job_id: u64,
    percent: u8,
    step: &str,
    message: &str,
) {
    let mut cur = job.write().await;
    if cur.job_id == owner_job_id {
        let st = InstallJobState {
            state: "running".to_string(),
            percent,
            step: step.to_string(),
            message: message.to_string(),
            job_id: owner_job_id,
            instance_id: daemon_instance_id(),
            revision: next_install_revision(),
            outcome_code: None,
            model_name: cur.model_name.clone(),
            backend: cur.backend.clone(),
        };
        *cur = st.clone();
        drop(cur);
        let _ = tx.send(json!({"type": "setup_updated", "data": st}).to_string());
    }
}

async fn set_job_error_owned(
    job: &Arc<RwLock<InstallJobState>>,
    tx: &broadcast::Sender<String>,
    owner_job_id: u64,
    message: String,
) {
    let mut cur = job.write().await;
    if cur.job_id == owner_job_id {
        let st = InstallJobState {
            state: "error".to_string(),
            percent: 0,
            step: "Erro na instalação".to_string(),
            message,
            job_id: owner_job_id,
            instance_id: daemon_instance_id(),
            revision: next_install_revision(),
            outcome_code: Some("install_error".to_string()),
            model_name: cur.model_name.clone(),
            backend: cur.backend.clone(),
        };
        *cur = st.clone();
        drop(cur);
        // M-08: Always evict cached setup status on terminal job error so UI never regresses to `"running"`!
        crate::warm_cache::evict_prefix("setup");
        let _ = tx.send(json!({"type": "setup_updated", "data": st}).to_string());
    }
}

async fn mark_job_superseded_owned(
    job: &Arc<RwLock<InstallJobState>>,
    tx: &broadcast::Sender<String>,
    owner_job_id: u64,
) {
    let mut cur = job.write().await;
    if cur.job_id != owner_job_id {
        return;
    }
    cur.state = "idle".to_string();
    cur.revision = next_install_revision();
    cur.outcome_code = Some("activation_superseded".to_string());
    cur.step = "Substituído por ativação mais recente".to_string();
    cur.message = String::new();
    let snap = cur.clone();
    drop(cur);
    crate::warm_cache::evict_prefix("setup");
    let _ = tx.send(json!({"type": "setup_updated", "data": snap}).to_string());
}

async fn set_job_done_owned(
    job: &Arc<RwLock<InstallJobState>>,
    tx: &broadcast::Sender<String>,
    owner_job_id: u64,
    expected_activation_gen: Option<u64>,
    mut done: InstallJobState,
) -> bool {
    let mut cur = job.write().await;
    if cur.job_id != owner_job_id {
        return false;
    }
    if let Some(exp_gen) = expected_activation_gen {
        if current_activation_generation() != exp_gen {
            // F-M03: Another activation committed after this download persisted config —
            // close the download bar cleanly without falsely announcing the superseded model!
            cur.state = "idle".to_string();
            cur.revision = next_install_revision();
            cur.outcome_code = Some("activation_superseded".to_string());
            cur.step = "Substituído por ativação mais recente".to_string();
            cur.message = String::new();
            let snap = cur.clone();
            drop(cur);
            crate::warm_cache::evict_prefix("setup");
            let _ = tx.send(json!({"type": "setup_updated", "data": snap}).to_string());
            return false;
        }
    }
    done.instance_id = daemon_instance_id();
    // M4: Always allocate monotonic `revision` STRICTLY INSIDE the job mutation lock!
    done.revision = next_install_revision();
    *cur = done.clone();
    drop(cur);
    // M-08: Always evict cached setup status on terminal job completion!
    crate::warm_cache::evict_prefix("setup");
    let _ = tx.send(json!({"type": "setup_updated", "data": done}).to_string());
    true
}

fn create_windows_silent_launcher(exe: &str, open_browser: bool) -> Result<PathBuf> {
    let dir = EquinoxConfig::home_dir();
    std::fs::create_dir_all(&dir)?;
    let fname = if open_browser {
        "launch-equinox-app.vbs"
    } else {
        "start-equinox-silent.vbs"
    };
    let vbs_path = dir.join(fname);
    let flag = if open_browser { "serve --open" } else { "serve" };
    let script = format!(
        "Set WshShell = CreateObject(\"WScript.Shell\")\r\nWshShell.Run \"\"\"{exe}\"\" {flag}\", 0, False\r\n"
    );
    std::fs::write(&vbs_path, script)?;
    Ok(vbs_path)
}

/// Installs a zero-terminal app shortcut in the user's Start Menu / Desktop (Windows) or Applications (Linux).
pub fn install_app_shortcut() -> Result<String> {
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "equinox".to_string());

    if cfg!(windows) {
        let vbs = create_windows_silent_launcher(&exe, true)?;
        let vbs_str = vbs.to_string_lossy().replace('\'', "''");
        let ps = format!(
            r#"$ws = New-Object -ComObject WScript.Shell;
$startMenu = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Equinox.lnk';
$desktop = Join-Path ([Environment]::GetFolderPath('Desktop')) 'Equinox.lnk';
foreach ($lnkPath in @($startMenu, $desktop)) {{
  $s = $ws.CreateShortcut($lnkPath);
  $s.TargetPath = 'wscript.exe';
  $s.Arguments = '"{vbs_str}"';
  $s.Description = 'Equinox — Suas IAs trabalhando juntas';
  $s.Save();
}}"#
        );
        let out = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &ps])
            .output()?;
        if !out.status.success() {
            return Err(anyhow!(
                "Não foi possível criar atalho: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        bump_setup_revision();
        Ok("Atalho do Equinox criado na Área de Trabalho e no Menu Iniciar (abre sem janela preta)!".to_string())
    } else {
        Ok(format!("Use `{exe} serve --open` para iniciar e abrir o Equinox no navegador."))
    }
}

/// True when `local_engine` still carries the untouched factory default (`:8080/v1` placeholder),
/// so `onboard --apply --local-engine auto` can wire Ollama/Magnitude without overwriting custom setups.
fn is_factory_default_local_engine(le: &config::LocalEngineConfig) -> bool {
    le.coder_backend.is_none()
        && le.coder_endpoint.is_none()
        && le.coder_model.is_none()
        && (le.endpoint.trim() == "http://127.0.0.1:8080/v1"
            || le.model.trim().is_empty()
            || le.model.trim() == "Qwen4-35B-A3B-Fable-5-Coding-Distilled")
}

/// Returns a Magnitude-supported fallback model ID (never unsupported `qwen3moe` / `gpt-oss` families).
fn fallback_supported_magnitude_model(hw: &config::HardwareProfile) -> &'static str {
    let has_12gb_gpu = hw
        .gpu
        .as_ref()
        .map(|g| g.vram_total_mb >= 12_000)
        .unwrap_or(false);
    if hw.ram_total_mb >= 28_000 && has_12gb_gpu {
        "hf:ISTA-DASLab/Qwen4-35B-A3B-GSQ-RCO-GGUF/Qwen4-35B-A3B-GSQ-RCO-IQ2_S-00001-of-00002.gguf"
    } else {
        "qwen3.5:9b"
    }
}

/// 100% READ-ONLY Dry-Run Preview (`equinox onboard [--local-engine auto|ollama|magnitude]`):
/// Runs BEFORE initializing ~/.equinox/config.toml or SQLite, listing exact target files and surgical edits.
/// Security: NEVER auto-executes remote shell installers (`irm | iex` / `curl | sh`).
pub fn run_onboard_dry_run_cli(local_engine: Option<&str>, mcp_only: bool) -> Result<String> {
    let hw = config::detect_hardware();
    let home = dirs::home_dir().ok_or_else(|| anyhow!("Home directory not found"))?;
    let claude_ok = which_binary("claude").is_some()
        || home.join(".claude").exists()
        || claude_desktop_config_path().and_then(|p| p.parent().map(|d| d.exists())).unwrap_or(false);
    let codex_ok = which_binary("codex").is_some() || home.join(".codex").exists();
    let agy_ok = which_binary("agy").is_some() || home.join(".gemini").join("antigravity").exists();
    let gemini_cli_ok = which_binary("gemini").is_some() || home.join(".gemini").join("settings.json").exists();
    let ollama_ok = which_binary("ollama").is_some();
    let mag_ok = which_binary("magnitude").is_some();
    let engine_pref = local_engine
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "auto".to_string());

    let mut lines = vec![
        "=== EQUINOX ZERO-FRICTION ONBOARD (DRY-RUN READ-ONLY) ===".to_string(),
        format!(
            "Hardware : {} ({} MB RAM)",
            hw.gpu.as_ref().map(|g| g.name.as_str()).unwrap_or(&hw.cpu_brand),
            hw.ram_total_mb
        ),
        format!(
            "Detected : Claude={} | Codex={} | Antigravity={} | GeminiCLI={} | Ollama={} | Magnitude={}",
            if claude_ok { "yes" } else { "no" },
            if codex_ok { "yes" } else { "no" },
            if agy_ok { "yes" } else { "no" },
            if gemini_cli_ok { "yes" } else { "no" },
            if ollama_ok { "yes" } else { "no" },
            if mag_ok { "yes" } else { "no" }
        ),
        format!("Engine   : --local-engine {engine_pref}"),
        format!(
            "Scope    : {}",
            if mcp_only {
                "--mcp-only (MCP server registration only — ZERO hooks, ZERO edits to CLAUDE.md/AGENTS.md/GEMINI.md)"
            } else {
                "full (MCP + optional PreToolUse hooks + fenced protocol rules; pass --mcp-only to skip hooks & rule files)"
            }
        ),
        "Mode     : DRY-RUN PREVIEW (ZERO files created or modified — not even ~/.equinox/)".to_string(),
        format!(
            "Planned surgical edits on `equinox onboard --apply{}`:",
            if mcp_only { " --mcp-only" } else { "" }
        ),
    ];
    if engine_pref == "magnitude" {
        lines.push("  • Local Engine   : configure coder lane -> Magnitude (`http://127.0.0.1:10100/inference/v1`, WDDM VRAM mutual exclusion enabled)".to_string());
        lines.push(format!("  • Privacy Note   : {}", MAGNITUDE_PRIVACY_NOTE_EN));
        if !mag_ok {
            lines.push("  • Note           : `magnitude` CLI not on PATH — bundled auto-provision runs on `equinox serve` (Equinox never auto-runs remote shell pipes).".to_string());
        }
    } else if engine_pref == "ollama" {
        lines.push("  • Local Engine   : configure primary local engine -> Ollama (`http://127.0.0.1:11434/v1`, 100% offline zero-telemetry)".to_string());
    } else {
        lines.push("  • Local Engine   : auto-detect Ollama (`:11434`) fast lane + bundled Magnitude (`:10100`) Dual-Lane coder if still factory default (never overwrites custom setups)".to_string());
    }
    if claude_ok {
        lines.push(format!(
            "  • Claude Code    : add MCP `equinox` in {} (immutable backup -> *.equinox.orig.bak)",
            home.join(".claude.json").display()
        ));
        if let Some(dp) = claude_desktop_config_path() {
            if dp.parent().map(|p| p.exists()).unwrap_or(false) {
                lines.push(format!("  • Claude Desktop : upsert `mcpServers.equinox` in {}", dp.display()));
            }
        }
    }
    if codex_ok {
        lines.push(format!(
            "  • Codex          : upsert `[mcp_servers.equinox]` via toml_edit in {} (preserves comments/other tables)",
            home.join(".codex").join("config.toml").display()
        ));
    }
    if agy_ok {
        lines.push(format!(
            "  • Antigravity    : upsert `mcpServers.equinox` in {} (strict JSON + atomic rename)",
            home.join(".gemini").join("antigravity").join("mcp_config.json").display()
        ));
    }
    if gemini_cli_ok {
        lines.push(format!(
            "  • Gemini CLI     : upsert `mcpServers.equinox` in {} (strict JSON + atomic rename)",
            home.join(".gemini").join("settings.json").display()
        ));
    }
    if mcp_only {
        lines.push("  • Hooks & Rules  : skipped (--mcp-only — ZERO PreToolUse hooks and ZERO edits to CLAUDE.md/AGENTS.md/GEMINI.md; optional toggle inside Equinox Studio later)".to_string());
        lines.push("Next     : Run `equinox onboard --apply --mcp-only` to connect MCP cleanly with immutable `.equinox.orig.bak` backups.".to_string());
    } else {
        lines.push("  • Hooks          : install PreToolUse (Claude/Codex/Antigravity) + Antigravity PreInvocation + SessionStart + Claude UserPromptSubmit + RTK Bash filter (backups -> *.equinox.orig.bak)".to_string());
        lines.push("  • Protocols      : upsert fenced `<!-- EQUINOX:BEGIN -->...<!-- EQUINOX:END -->` block in CLAUDE.md, AGENTS.md, GEMINI.md (preserves existing user rules)".to_string());
        lines.push("Next     : Run `equinox onboard --apply` (or add `--mcp-only` to skip hooks & rule files) with immutable `.equinox.orig.bak` backups.".to_string());
    }
    lines.push("Rollback : Run `equinox uninstall --restore` at any time to remove ONLY Equinox while preserving post-install edits.".to_string());
    Ok(lines.join("\n"))
}

/// Zero-Friction Safe Onboarding (`equinox onboard --apply [--mcp-only] [--local-engine auto|ollama|magnitude]`):
/// Connects detected AI clients with write-once `.equinox.orig.bak` backups and optional local engine wiring.
pub async fn run_onboard_cli(
    db: &Db,
    cfg: &mut EquinoxConfig,
    tx: &broadcast::Sender<String>,
    apply: bool,
    local_engine: Option<&str>,
    mcp_only: bool,
) -> Result<String> {
    if !apply {
        return run_onboard_dry_run_cli(local_engine, mcp_only);
    }
    let hw = config::detect_hardware();
    let home = dirs::home_dir().ok_or_else(|| anyhow!("Home directory not found"))?;
    let claude_ok = which_binary(&cfg.providers.claude_bin).is_some()
        || home.join(".claude").exists()
        || claude_desktop_config_path().and_then(|p| p.parent().map(|d| d.exists())).unwrap_or(false);
    let codex_ok = which_binary(&cfg.providers.codex_bin).is_some() || home.join(".codex").exists();
    let gemini_ok = which_binary("agy").is_some()
        || which_binary(&cfg.providers.gemini_bin).is_some()
        || home.join(".gemini").join("antigravity").exists()
        || home.join(".gemini").join("settings.json").exists();

    let mut lines = vec![
        "=== EQUINOX ZERO-FRICTION ONBOARD (APPLIED) ===".to_string(),
        format!(
            "Hardware : {} ({} MB RAM)",
            hw.gpu.as_ref().map(|g| g.name.as_str()).unwrap_or(&hw.cpu_brand),
            hw.ram_total_mb
        ),
    ];

    let effective_pref = local_engine
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "auto".to_string());

    match effective_pref.as_str() {
        "magnitude" => {
                // C12-M01: Capture in-process activation generation AND persisted disk revision
                // BEFORE asynchronous Magnitude discovery so concurrent Studio/CLI writes are
                // NEVER overwritten when onboarding discovery finishes!
                let onboard_entry_act_gen = current_activation_generation();
                let onboard_entry_disk_rev = cfg.local_engine.config_revision;
                // M-12 + H-01 + C12-M03: Probe Magnitude via credential-isolated & credential-qualified
                // onboarding helper so pre-existing keys from another origin are never disclosed AND
                // an unauthorized coder key is never masked by primary/anonymous probes!
                let mag_b = probe_magnitude_for_onboarding(
                    &cfg.local_engine,
                    "http://127.0.0.1:10100/inference/v1",
                )
                .await;
                let live_recs = config::probe_magnitude_recommendations_cached_async(false).await;
                let default_mag_model = live_recs
                    .iter()
                    .find(|m| !m.model_id.trim().is_empty())
                    .map(|m| m.model_id.clone())
                    .unwrap_or_else(|| fallback_supported_magnitude_model(&hw).to_string());
                let vram_total_mb = hw.gpu.as_ref().map(|g| g.vram_total_mb);
                let resolved_coder_model = mag_b
                    .as_ref()
                    .and_then(|b| {
                        // Prefer a coding-suitable model that fits safe host RAM admission over embed/oversized models!
                        b.models
                            .iter()
                            .find(|m| {
                                let l = m.to_ascii_lowercase();
                                if l.contains("embed") || l.contains("0.5b") || l.contains("1.5b") {
                                    return false;
                                }
                                let mut cand = cfg.clone();
                                cand.local_engine.coder_backend = Some("magnitude".into());
                                cand.local_engine.coder_endpoint = Some("http://127.0.0.1:10100/inference/v1".into());
                                cand.local_engine.coder_model = Some((*m).clone());
                                crate::worker::evaluate_cold_load_ram_admission(
                                    &cand,
                                    false,
                                    hw.ram_available_mb,
                                    vram_total_mb,
                                )
                                .is_ok()
                            })
                            .cloned()
                    })
                    .unwrap_or_else(|| default_mag_model.clone());
                let mag_online = mag_b.is_some();
                let mag_model_ready = mag_b
                    .as_ref()
                    .map(|b| b.models.iter().any(|m| m.eq_ignore_ascii_case(&resolved_coder_model)))
                    .unwrap_or(false);

                let committed = commit_local_engine_mutation_if_unmodified(
                    cfg,
                    onboard_entry_act_gen,
                    onboard_entry_disk_rev,
                    |c| {
                        c.local_engine.set_coder_endpoint(
                            Some("http://127.0.0.1:10100/inference/v1".to_string()),
                            Some("magnitude".to_string()),
                        );
                        c.local_engine.coder_model = Some(resolved_coder_model.clone());
                        Ok(())
                    },
                )?;
                if committed.is_some() {
                    let status_tag = if mag_online && mag_model_ready {
                        "online & model ready"
                    } else if mag_online {
                        "daemon online (model pending pull)"
                    } else if which_binary("magnitude").is_some() {
                        "CLI installed, daemon offline (`magnitude serve`)"
                    } else {
                        "configured, CLI auto-provisions on `equinox serve`"
                    };
                    lines.push(format!(
                        "  ✓ local-engine: Dual-Lane coder -> Magnitude (`http://127.0.0.1:10100/inference/v1`, model `{resolved_coder_model}`, status: {status_tag})"
                    ));
                    lines.push(format!("  ℹ privacy: {}", MAGNITUDE_PRIVACY_NOTE_EN));
                } else {
                    lines.push(
                        "  ℹ local-engine: skipped Magnitude coder write because a newer local_engine configuration was saved during discovery.".to_string(),
                    );
                }
        }
        "ollama" => {
                // M-12 + C2-H01: Clear stale primary credentials on origin change AND clear coder overrides so 100% offline claim is truthful!
                let _ = commit_local_engine_mutation(cfg, |c| {
                    c.local_engine
                        .set_primary_endpoint("http://127.0.0.1:11434/v1".to_string(), Some("auto"));
                    c.local_engine.clear_coder_lane();
                    let is_mag_model = catalog::all_models()
                        .iter()
                        .any(|m| m.install_method == "magnitude" && m.source_ref.eq_ignore_ascii_case(&c.local_engine.model));
                    if is_mag_model {
                        c.local_engine.model.clear();
                    }
                    Ok(())
                })?;
                lines.push("  ✓ local-engine: primary engine set to Ollama (`http://127.0.0.1:11434/v1`, coder lane cleared, 100% offline zero-telemetry)".to_string());
        }
        "auto" => {
            if is_factory_default_local_engine(&cfg.local_engine) {
                let entry_act_gen = current_activation_generation();
                let entry_disk_rev = cfg.local_engine.config_revision;
                let ollama_models = match detect_ollama_models_probe("http://127.0.0.1:11434").await {
                    OllamaTagsProbe::Ready(live) => live,
                    _ => Vec::new(),
                };
                let chosen_ollama = ollama_models
                    .iter()
                    .find(|m| m.to_ascii_lowercase().contains("granite4:tiny"))
                    .or_else(|| ollama_models.iter().find(|m| m.to_ascii_lowercase().contains("qwen3.5:9b")))
                    .or_else(|| {
                        ollama_models
                            .iter()
                            .find(|m| !m.to_ascii_lowercase().contains("embed"))
                    })
                    .cloned();

                let mag_b = if !cfg.local_engine.disable_bundled_magnitude {
                    probe_magnitude_for_onboarding(
                        &cfg.local_engine,
                        "http://127.0.0.1:10100/inference/v1",
                    )
                    .await
                } else {
                    None
                };
                let chosen_mag = if !cfg.local_engine.disable_bundled_magnitude {
                    let from_inv = mag_b.as_ref().and_then(|b| {
                        b.models
                            .iter()
                            .find(|m| !m.to_ascii_lowercase().contains("embed"))
                            .cloned()
                    });
                    if from_inv.is_some() {
                        from_inv
                    } else {
                        let live_recs = config::probe_magnitude_recommendations_cached_async(false).await;
                        live_recs
                            .iter()
                            .find(|m| !m.model_id.trim().is_empty())
                            .map(|m| m.model_id.clone())
                            .or_else(|| Some(fallback_supported_magnitude_model(&hw).to_string()))
                    }
                } else {
                    None
                };

                if chosen_ollama.is_some() || chosen_mag.is_some() {
                    let co = chosen_ollama.clone();
                    let cm = chosen_mag.clone();
                    let committed = commit_local_engine_mutation_if_unmodified(
                        cfg,
                        entry_act_gen,
                        entry_disk_rev,
                        |c| {
                            if let Some(ref om) = co {
                                c.local_engine.set_primary_endpoint_with_backend(
                                    "http://127.0.0.1:11434/v1".to_string(),
                                    Some("ollama"),
                                    Some("ollama"),
                                );
                                c.local_engine.model = om.clone();
                            }
                            if let Some(ref mm) = cm {
                                c.local_engine.set_coder_endpoint(
                                    Some("http://127.0.0.1:10100/inference/v1".to_string()),
                                    Some("magnitude".to_string()),
                                );
                                c.local_engine.coder_model = Some(mm.clone());
                            }
                            Ok(())
                        },
                    )?;
                    if committed.is_some() {
                        if let Some(om) = chosen_ollama {
                            lines.push(format!("  ✓ local-engine: Ollama fast lane auto-wired -> `{om}` (`:11434`)"));
                        }
                        if let Some(mm) = chosen_mag {
                            lines.push(format!(
                                "  ✓ local-engine: Magnitude Dual-Lane coder auto-wired -> `{mm}` (`:10100`)"
                            ));
                        }
                    }
                }
            } else {
                lines.push("  ℹ local-engine: kept existing custom configuration untouched.".to_string());
            }
        }
        other => {
            return Err(anyhow!(
                "Invalid `--local-engine` preset `{other}` — expected `auto`, `ollama`, or `magnitude`."
            ));
        }
    }

    let mut connected = Vec::new();
    for (name, present) in [("claude", claude_ok), ("codex", codex_ok), ("gemini", gemini_ok)] {
        if !present {
            continue;
        }
        match connect_provider(name, cfg, db, tx).await {
            Ok(msg) => {
                connected.push(name);
                lines.push(format!("  ✓ {name}: {msg}"));
            }
            Err(err) => {
                lines.push(format!("  ! {name}: skipped ({err})"));
            }
        }
    }

    if mcp_only {
        lines.push("  ℹ hooks    : skipped (--mcp-only — ZERO PreToolUse/PreInvocation hooks installed; enable anytime in Studio)".to_string());
        lines.push("  ℹ protocols: skipped (--mcp-only — CLAUDE.md, AGENTS.md, GEMINI.md untouched; enable anytime in Studio)".to_string());
    } else {
        // Sync PreToolUse / PreInvocation / SessionStart / UserPromptSubmit hooks + RTK filter with backups
        let exe = std::env::current_exe()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| "equinox".to_string());
        let _ = cfg.mutate_locked(|c| {
            c.routing.enforce_hooks = true;
            Ok(())
        });
        let mut synced_hooks = Vec::new();
        let gemini_hooks_path = home.join(".gemini").join("config").join("hooks.json");
        if gemini_ok {
            let _ = backup_pristine_once(&gemini_hooks_path);
            if let Ok(true) = sync_gemini_hooks_at(&gemini_hooks_path, true, &exe) {
                synced_hooks.push("Antigravity");
            }
        }
        let claude_settings_path = home.join(".claude").join("settings.json");
        if claude_ok {
            let _ = backup_pristine_once(&claude_settings_path);
            if let Ok(true) = sync_claude_hooks_at(&claude_settings_path, true, &exe) {
                synced_hooks.push("Claude");
            }
        }
        let codex_hooks_path = home.join(".codex").join("hooks.json");
        if codex_ok {
            let _ = backup_pristine_once(&codex_hooks_path);
            if let Ok(true) = sync_codex_hooks_at(&codex_hooks_path, true, &exe) {
                synced_hooks.push("Codex");
            }
        }
        if !synced_hooks.is_empty() {
            lines.push(format!(
                "  ✓ hooks: enabled across {} (PreToolUse + Antigravity PreInvocation + RTK filter)",
                synced_hooks.join(", ")
            ));
        }

        match set_provider_protocols(true, &cfg.routing.offload_mode, db, tx) {
            Ok(pmsg) => lines.push(format!("  ✓ protocols: {pmsg}")),
            Err(err) => lines.push(format!("  ! protocols: skipped ({err})")),
        }
    }

    lines.push(format!(
        "Summary  : Connected {} client(s). Launch Studio with `equinox serve --open` or undo cleanly with `equinox uninstall --restore`.",
        connected.len()
    ));
    lines.push(
        "Open Bench: Telemetry is OFF by default. When Studio opens, you can inspect your exact JSON payload (numbers & enums only, zero code/paths) and opt in to help build the open eqx-bench/v1 AI benchmark."
            .to_string(),
    );
    Ok(lines.join("\n"))
}

/// Clean Conflict-Aware Reversibility (`equinox uninstall [--restore]`):
/// Surgically removes ONLY Equinox MCP entries, Equinox hooks, and fenced protocol blocks (`CLAUDE.md`/`AGENTS.md`/`GEMINI.md`)
/// across all clients — preserving 100% of unrelated user edits made after installation.
pub fn run_uninstall_restore_cli(restore_backups: bool) -> Result<String> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("Home directory not found"))?;
    let mut actions = Vec::new();
    let mut warnings = Vec::new();

    // 1. Codex config.toml — surgical toml_edit removal OR pre-existing registration restore (preserves post-install edits!)
    let codex_cfg = home.join(".codex").join("config.toml");
    if codex_cfg.is_file() {
        let raw = std::fs::read_to_string(&codex_cfg)?;
        let bak_raw = if restore_backups {
            std::fs::read_to_string(pristine_backup_path(&codex_cfg)).ok()
        } else {
            None
        };
        let expected_exe = read_installed_manifest_command(&codex_cfg);
        let (cleaned, changed, restored_orig) =
            remove_or_restore_codex_mcp_toml(&raw, bak_raw.as_deref(), expected_exe.as_deref())?;
        if changed {
            atomic_write_text(&codex_cfg, &cleaned)?;
            retire_lifecycle_markers(&codex_cfg);
            if restored_orig {
                actions.push("Codex: restored pre-existing [mcp_servers.equinox] from pristine backup (post-install edits preserved)".to_string());
            } else {
                actions.push("Codex: removed [mcp_servers.equinox] via toml_edit (post-install edits preserved)".to_string());
            }
        } else if raw.contains("[mcp_servers.equinox]") {
            warnings.push("Codex: preserved user-customized [mcp_servers.equinox] registration".to_string());
        }
    } else {
        retire_lifecycle_markers(&codex_cfg);
    }

    // 2. JSON MCP configs: Antigravity, Gemini CLI, Claude Code, Claude Desktop
    let mut json_targets: Vec<(&str, PathBuf)> = vec![
        ("Antigravity", home.join(".gemini").join("antigravity").join("mcp_config.json")),
        ("Gemini CLI", home.join(".gemini").join("settings.json")),
        ("Claude Code", home.join(".claude.json")),
    ];
    if let Some(desktop) = claude_desktop_config_path() {
        json_targets.push(("Claude Desktop", desktop));
    }
    for (label, path) in json_targets {
        if path.is_file() {
            match remove_or_restore_json_mcp_server(&path, restore_backups) {
                Ok((true, true)) => actions.push(format!("{label}: restored pre-existing `mcpServers.equinox` from pristine backup (post-install edits preserved)")),
                Ok((true, false)) => actions.push(format!("{label}: removed `mcpServers.equinox` cleanly (post-install edits preserved)")),
                Ok((false, _)) => {}
                Err(e) => warnings.push(format!("{label}: skipped ({e})")),
            }
        }
    }

    // 3. Hooks cleanup (BOTH ~/.gemini/config/hooks.json AND legacy ~/.gemini/antigravity/hooks.json, plus Claude & Codex)
    let hook_targets = [
        ("Gemini/Antigravity hooks", home.join(".gemini").join("config").join("hooks.json"), "gemini"),
        ("Antigravity legacy hooks", home.join(".gemini").join("antigravity").join("hooks.json"), "gemini"),
        ("Claude hooks", home.join(".claude").join("settings.json"), "claude"),
        ("Codex hooks", home.join(".codex").join("hooks.json"), "codex"),
    ];
    for (label, path, kind) in hook_targets {
        if !path.is_file() {
            continue;
        }
        let res = match kind {
            "gemini" => sync_gemini_hooks_at(&path, false, ""),
            "claude" => sync_claude_hooks_at(&path, false, ""),
            _ => sync_codex_hooks_at(&path, false, ""),
        };
        match res {
            Ok(true) => actions.push(format!("{label}: removed Equinox hooks cleanly")),
            Ok(false) => {}
            Err(e) => warnings.push(format!("{label}: skipped ({e})")),
        }
    }

    // 4. Protocol files cleanup (CLAUDE.md, AGENTS.md, GEMINI.md — strips ONLY <!-- EQUINOX:BEGIN -->...<!-- EQUINOX:END -->)
    for ppath in protocol_target_files() {
        if !ppath.is_file() {
            continue;
        }
        if let Ok(raw) = std::fs::read_to_string(&ppath) {
            if raw.contains(PROTOCOL_BEGIN) {
                let stripped = strip_fenced_markers(&raw, PROTOCOL_BEGIN, PROTOCOL_END);
                atomic_write_text(&ppath, &stripped)?;
                actions.push(format!(
                    "Protocol file {}: removed Equinox block (user instructions preserved)",
                    ppath.display()
                ));
            }
        }
    }

    if actions.is_empty() && warnings.is_empty() {
        Ok("No Equinox MCP registrations, hooks, or protocol blocks found — environment is already clean.".to_string())
    } else {
        let mut out = vec!["=== EQUINOX UNINSTALL COMPLETE ===".to_string()];
        for a in actions {
            out.push(format!("  ✓ {a}"));
        }
        for w in warnings {
            out.push(format!("  ! {w}"));
        }
        Ok(out.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_windows_cuda_and_cudart_assets_from_real_release_names() {
        let assets = vec![
            json!({"name": "cudart-llama-bin-win-cuda-12.4-x64.zip", "browser_download_url": "https://example/cudart124.zip"}),
            json!({"name": "cudart-llama-bin-win-cuda-13.5-x64.zip", "browser_download_url": "https://example/cudart135.zip"}),
            json!({"name": "llama-b13267-bin-win-cpu-x64.zip", "browser_download_url": "https://example/cpu.zip"}),
            json!({"name": "llama-b13267-bin-win-cuda-12.4-x64.zip", "browser_download_url": "https://example/cuda124.zip"}),
            json!({"name": "llama-b13267-bin-win-cuda-13.5-x64.zip", "browser_download_url": "https://example/cuda135.zip"}),
        ];
        if cfg!(windows) {
            let picked = select_llama_assets_for_platform(&assets, true);
            assert_eq!(picked.len(), 2);
            assert_eq!(picked[0].0, "llama-b13267-bin-win-cuda-12.4-x64.zip");
            assert_eq!(picked[1].0, "cudart-llama-bin-win-cuda-12.4-x64.zip");
        }
    }

    #[test]
    fn protocol_blocks_distinguish_balanced_and_maximum_modes() {
        let balanced = equinox_protocol_block("balanced");
        let max = equinox_protocol_block("maximum");
        assert!(balanced.contains("equinox_offload_task"));
        assert!(balanced.contains("equinox_apply_work_order"));
        assert!(balanced.contains("equinox_compress_context"));
        assert!(max.contains("Arquitetura Híbrida Inteligente"));
        assert!(max.contains("equinox_compress_context"));
        assert!(OFFLOAD_SKILL_MD.contains("name: offload"));
    }

    #[test]
    fn hooks_sync_merges_and_removes_cleanly_across_all_three_providers() {
        let dir = std::env::temp_dir().join(format!("equinox_hooks_sync_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = "D:/Projects/Equinox/target/release/equinox.exe";

        // 1. Antigravity: preserves user's other named hooks
        let gemini_path = dir.join("gemini_hooks.json");
        std::fs::write(&gemini_path, r#"{"my-custom-hook":{"enabled":true}}"#).unwrap();
        sync_gemini_hooks_at(&gemini_path, true, exe).unwrap();
        let g_val: Value = serde_json::from_str(&std::fs::read_to_string(&gemini_path).unwrap()).unwrap();
        assert!(g_val.get("my-custom-hook").is_some());
        assert!(g_val["equinox-offload-guard"]["PreToolUse"][0]["matcher"].as_str().unwrap().contains("write_file|edit_file"));
        assert!(g_val["equinox-offload-guard"]["PreInvocation"][0]["command"].as_str().unwrap().contains("hook pre-invocation --provider gemini"));
        assert!(g_val["equinox-offload-guard"]["SessionStart"].is_array());
        sync_gemini_hooks_at(&gemini_path, false, exe).unwrap();
        let g_off: Value = serde_json::from_str(&std::fs::read_to_string(&gemini_path).unwrap()).unwrap();
        assert!(g_off.get("my-custom-hook").is_some());
        assert!(g_off.get("equinox-offload-guard").is_none());

        // 2. Claude Code: preserves existing permissions, env, plugins, and custom hooks
        let claude_path = dir.join("claude_settings.json");
        std::fs::write(
            &claude_path,
            r#"{"env":{"FOO":"1"},"permissions":{"allow":["Bash(ls:*)"]},"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"echo user"}]}]}}"#,
        )
        .unwrap();
        sync_claude_hooks_at(&claude_path, true, exe).unwrap();
        // Idempotent second call must not duplicate
        sync_claude_hooks_at(&claude_path, true, exe).unwrap();
        let c_val: Value = serde_json::from_str(&std::fs::read_to_string(&claude_path).unwrap()).unwrap();
        assert_eq!(c_val["env"]["FOO"], "1");
        assert_eq!(c_val["hooks"]["PreToolUse"].as_array().unwrap().len(), 2);
        assert!(c_val["hooks"]["PreToolUse"][1]["matcher"].as_str().unwrap().contains("Bash|Read|Agent"));
        sync_claude_hooks_at(&claude_path, false, exe).unwrap();
        let c_off: Value = serde_json::from_str(&std::fs::read_to_string(&claude_path).unwrap()).unwrap();
        assert_eq!(c_off["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
        assert_eq!(c_off["hooks"]["PreToolUse"][0]["matcher"], "Bash");

        // 3. Codex: creates valid hooks.json and cleans up without error
        let codex_path = dir.join("codex_hooks.json");
        sync_codex_hooks_at(&codex_path, true, exe).unwrap();
        let o_val: Value = serde_json::from_str(&std::fs::read_to_string(&codex_path).unwrap()).unwrap();
        let codex_matcher = o_val["hooks"]["PreToolUse"][0]["matcher"].as_str().unwrap();
        assert!(codex_matcher.contains("exec|"));
        assert!(codex_matcher.contains("apply_patch"));
        assert!(o_val["hooks"]["SessionStart"].is_array());
        assert!(o_val["hooks"]["UserPromptSubmit"].is_array());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_model_after_uninstall_prefers_coding_models_over_tiny() {
        let installed = vec!["qwen2.5:1.5b".to_string(), "gpt-oss:20b".to_string(), "qwen3.5:9b".to_string()];
        assert_eq!(
            select_fallback_model_after_uninstall(&installed).as_deref(),
            Some("gpt-oss:20b")
        );
        let only_small = vec!["qwen2.5:1.5b".to_string()];
        assert_eq!(
            select_fallback_model_after_uninstall(&only_small).as_deref(),
            Some("qwen2.5:1.5b")
        );
        assert_eq!(select_fallback_model_after_uninstall(&[]), None);
    }

    #[test]
    fn pristine_backup_is_immutable_across_repeated_runs_and_toml_edit_preserves_post_install_edits() {
        let dir = std::env::temp_dir().join(format!("eq_reversibility_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Codex TOML: apply twice -> pristine backup unchanged; add user edit -> uninstall keeps user edit!
        let toml_path = dir.join("config.toml");
        let original = "# User custom header\nmodel = \"gpt-6.3-astra\"\n\n[mcp_servers.other]\ncommand = \"other-mcp\"\n";
        std::fs::write(&toml_path, original).unwrap();

        backup_pristine_once(&toml_path).unwrap();
        let after_first = upsert_codex_mcp_toml(&std::fs::read_to_string(&toml_path).unwrap(), "D:/bin/equinox.exe").unwrap();
        atomic_write_text(&toml_path, &after_first).unwrap();

        // Second apply MUST NOT overwrite pristine backup
        backup_pristine_once(&toml_path).unwrap();
        let after_second = upsert_codex_mcp_toml(&std::fs::read_to_string(&toml_path).unwrap(), "D:/bin/equinox.exe").unwrap();
        atomic_write_text(&toml_path, &after_second).unwrap();

        let bak_content = std::fs::read_to_string(pristine_backup_path(&toml_path)).unwrap();
        assert_eq!(bak_content, original);

        // User adds another server AFTER Equinox install
        let with_user_edit = format!("{}\n[mcp_servers.later]\ncommand = \"later-mcp\"\n", after_second);
        atomic_write_text(&toml_path, &with_user_edit).unwrap();

        let (cleaned, removed) = remove_codex_mcp_toml(&std::fs::read_to_string(&toml_path).unwrap()).unwrap();
        assert!(removed);
        assert!(!cleaned.contains("equinox"));
        assert!(cleaned.contains("other-mcp"));
        assert!(cleaned.contains("later-mcp"));
        assert!(cleaned.contains("# User custom header"));

        // 2. Corrupt JSON in Gemini/Codex hooks MUST fail loudly and leave file bytes untouched!
        let corrupt_json = dir.join("corrupt.json");
        let bad_bytes = "{ invalid json !!!";
        std::fs::write(&corrupt_json, bad_bytes).unwrap();
        assert!(upsert_json_mcp_server(&corrupt_json, "equinox").is_err());
        assert!(sync_gemini_hooks_at(&corrupt_json, true, "equinox").is_err());
        assert!(sync_codex_hooks_at(&corrupt_json, true, "equinox").is_err());
        assert_eq!(std::fs::read_to_string(&corrupt_json).unwrap(), bad_bytes);

        // 3. Mixed hook group: removing Equinox MUST preserve unrelated sibling hooks in the same group!
        let mixed_path = dir.join("mixed_claude.json");
        std::fs::write(
            &mixed_path,
            r#"{"hooks":{"PreToolUse":[{"matcher":"Write","hooks":[{"type":"command","command":"equinox hook pre-tool --provider claude"},{"type":"command","command":"echo keep-me"}]}]}}"#,
        )
        .unwrap();
        sync_claude_hooks_at(&mixed_path, false, "equinox").unwrap();
        let after_mixed: Value = serde_json::from_str(&std::fs::read_to_string(&mixed_path).unwrap()).unwrap();
        let kept_hooks = after_mixed["hooks"]["PreToolUse"][0]["hooks"].as_array().unwrap();
        assert_eq!(kept_hooks.len(), 1);
        assert_eq!(kept_hooks[0]["command"], "echo keep-me");

        // 4. Restore pre-existing Equinox registration while keeping post-install edits!
        let orig_with_eq = "[mcp_servers.equinox]\ncommand = \"/old/custom/equinox\"\nargs = [\"mcp\"]\n";
        let cur_with_later = "[mcp_servers.equinox]\ncommand = \"/new/equinox\"\nargs = [\"mcp\"]\n\n[mcp_servers.added_later]\ncommand = \"later\"\n";
        let (restored, changed, was_orig) = remove_or_restore_codex_mcp_toml(cur_with_later, Some(orig_with_eq), None).unwrap();
        assert!(changed && was_orig);
        assert!(restored.contains("/old/custom/equinox"));
        assert!(restored.contains("added_later"));

        // 5. Initially absent config -> install x2 -> uninstall retires absence marker cleanly!
        let absent_json = dir.join("initially_absent_mcp.json");
        assert!(!absent_json.exists());
        upsert_json_mcp_server(&absent_json, "D:/bin/equinox.exe").unwrap();
        assert!(pristine_absent_marker_path(&absent_json).exists());
        assert!(!pristine_backup_path(&absent_json).exists());
        // Second install MUST STILL respect absence marker and NOT snapshot Equinox as original
        upsert_json_mcp_server(&absent_json, "D:/bin/equinox.exe").unwrap();
        assert!(!pristine_backup_path(&absent_json).exists());
        let (removed_ok, restored_preexisting) = remove_or_restore_json_mcp_server(&absent_json, true).unwrap();
        assert!(removed_ok && !restored_preexisting);
        assert!(!std::fs::read_to_string(&absent_json).unwrap().contains("equinox"));
        assert!(!pristine_absent_marker_path(&absent_json).exists(), "absence marker must retire after uninstall!");

        // 6. Uninstall -> user creates independent registration -> reinstall -> restore brings back user's registration!
        std::fs::write(
            &absent_json,
            r#"{"mcpServers":{"equinox":{"command":"/my/custom/server","args":["--serve"]}}}"#,
        )
        .unwrap();
        upsert_json_mcp_server(&absent_json, "D:/bin/equinox.exe").unwrap();
        assert!(pristine_backup_path(&absent_json).exists(), "fresh backup must capture user's independent registration");
        let (ok2, was_orig2) = remove_or_restore_json_mcp_server(&absent_json, true).unwrap();
        assert!(ok2 && was_orig2);
        assert!(std::fs::read_to_string(&absent_json).unwrap().contains("/my/custom/server"));

        // 7. User customizes Equinox registration (adds env) -> uninstall preserves customization instead of silently wiping!
        let cust_json = dir.join("customized_eq.json");
        std::fs::write(
            &cust_json,
            r#"{"mcpServers":{"equinox":{"command":"D:/bin/equinox.exe","args":["mcp"],"env":{"CUSTOM":"1"}}}}"#,
        )
        .unwrap();
        let (removed_cust, _) = remove_or_restore_json_mcp_server(&cust_json, false).unwrap();
        assert!(!removed_cust, "customized equinox entry must be preserved");
        assert!(std::fs::read_to_string(&cust_json).unwrap().contains("CUSTOM"));

        // 8. Old backup exists -> user deletes config -> reinstall -> restore MUST NOT resurrect obsolete backup!
        let del_json = dir.join("deleted_reinstall.json");
        std::fs::write(
            &del_json,
            r#"{"mcpServers":{"equinox":{"command":"/ancient/old","args":["mcp"]}}}"#,
        )
        .unwrap();
        backup_pristine_once(&del_json).unwrap();
        assert!(pristine_backup_path(&del_json).exists());
        std::fs::remove_file(&del_json).unwrap();
        upsert_json_mcp_server(&del_json, "D:/bin/equinox.exe").unwrap();
        assert!(!pristine_backup_path(&del_json).exists(), "stale pre-deletion backup must be retired");
        let (rem_del, res_del) = remove_or_restore_json_mcp_server(&del_json, true).unwrap();
        assert!(rem_del && !res_del);
        assert!(!std::fs::read_to_string(&del_json).unwrap().contains("/ancient/old"));

        // 9. Codex H5: 3-way conflict check BEFORE restore — user adds env AFTER install -> restore MUST NOT overwrite!
        let env_restore = dir.join("env_before_restore.json");
        std::fs::write(
            &env_restore,
            r#"{"mcpServers":{"equinox":{"command":"/pre/existing/equinox","args":["mcp"]}}}"#,
        )
        .unwrap();
        upsert_json_mcp_server(&env_restore, "D:/bin/equinox.exe").unwrap();
        // User manually adds custom env after install
        std::fs::write(
            &env_restore,
            r#"{"mcpServers":{"equinox":{"command":"D:/bin/equinox.exe","args":["mcp"],"env":{"MY_SECRET":"1"}}}}"#,
        )
        .unwrap();
        let (changed_env, restored_env) = remove_or_restore_json_mcp_server(&env_restore, true).unwrap();
        assert!(!changed_env && !restored_env, "restore must NOT discard post-install user env customizations!");
        assert!(std::fs::read_to_string(&env_restore).unwrap().contains("MY_SECRET"));

        // 10. Codex H5: Custom wrapper script `/opt/my-equinox-wrapper` is NOT Equinox-owned and MUST be preserved!
        let wrapper_json = dir.join("custom_wrapper.json");
        std::fs::write(
            &wrapper_json,
            r#"{"mcpServers":{"equinox":{"command":"/opt/my-equinox-wrapper","args":["mcp"]}}}"#,
        )
        .unwrap();
        let (removed_wrap, _) = remove_or_restore_json_mcp_server(&wrapper_json, false).unwrap();
        assert!(!removed_wrap, "custom wrapper containing 'equinox' substring must NOT be deleted!");
        assert!(std::fs::read_to_string(&wrapper_json).unwrap().contains("my-equinox-wrapper"));

        // 11. Codex M5: Codex TOML manifest records installed executable; a user-switched `/custom/bin/equinox` MUST be preserved!
        let toml_path = dir.join("codex_manifest.toml");
        let installed_toml = upsert_codex_mcp_toml("", "/installed/bin/equinox").unwrap();
        atomic_write_text(&toml_path, &installed_toml).unwrap();
        record_installed_manifest(&toml_path, "/installed/bin/equinox").unwrap();
        // User swaps to a custom build also named `equinox`
        let user_swapped = upsert_codex_mcp_toml(&installed_toml, "/custom/bin/equinox").unwrap();
        let expected = read_installed_manifest_command(&toml_path);
        assert_eq!(expected.as_deref(), Some("/installed/bin/equinox"));
        let (after_swap, changed_swap, _) =
            remove_or_restore_codex_mcp_toml(&user_swapped, None, expected.as_deref()).unwrap();
        assert!(!changed_swap, "User-selected alternative `equinox` binary must NOT be removed when manifest points elsewhere!");
        assert!(after_swap.contains("/custom/bin/equinox"));
        // Matching installed executable IS removed cleanly
        let (after_match, changed_match, _) =
            remove_or_restore_codex_mcp_toml(&installed_toml, None, expected.as_deref()).unwrap();
        assert!(changed_match && !after_match.contains("/installed/bin/equinox"));

        // 12. Cycle 8 M5: Backfill creates manifest ONLY for exact running binary & never for custom/extra-key entries!
        let pre_existing_toml = dir.join("pre_codex.toml");
        let pre_body = upsert_codex_mcp_toml("", "D:/bin/equinox.exe").unwrap();
        atomic_write_text(&pre_existing_toml, &pre_body).unwrap();
        assert!(
            !backfill_installed_manifest_if_exact(&pre_existing_toml, "D:/other/equinox.exe"),
            "Backfill must NOT claim ownership when command path differs!"
        );
        assert!(
            backfill_installed_manifest_if_exact(&pre_existing_toml, "D:/bin/equinox.exe"),
            "Backfill MUST create manifest when pre-existing config strictly matches running exe!"
        );
        assert_eq!(
            read_installed_manifest_command(&pre_existing_toml).as_deref(),
            Some("D:/bin/equinox.exe")
        );

        // 13. Cycle 9 M5: Inline TOML table custom fields are preserved on reconnect!
        let inline_raw = "[mcp_servers]\nequinox = { command = \"old\", args = [\"mcp\"], startup_timeout_sec = 45 }\n";
        let updated_inline = upsert_codex_mcp_toml(inline_raw, "D:/bin/equinox.exe").unwrap();
        assert!(updated_inline.contains("startup_timeout_sec = 45"), "Inline table custom key was dropped!\n{updated_inline}");
        assert!(updated_inline.contains("D:/bin/equinox.exe"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn l22_03_set_terse_mode_setter_advances_epoch_and_blocks_stale_economics_republication() {
        let dir = std::env::temp_dir().join(format!("eq_c23_terse_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("terse.db")).unwrap();
        let mut init_cfg = EquinoxConfig::default();
        init_cfg.routing.terse_mode = "off".into();
        let cfg_lock = Arc::new(RwLock::new(init_cfg));
        let (tx, mut rx) = broadcast::channel(8);
        let proto_md = dir.join("CLAUDE.md");

        // Capture epoch BEFORE invoking the real `set_terse_mode` setter
        let ep_before = EquinoxConfig::quota_cache_epoch();

        let res = set_terse_mode_with_protocol_files(
            "ultra",
            &cfg_lock,
            &db,
            &tx,
            vec![proto_md.clone()],
        )
        .await
        .unwrap();
        assert_eq!(res["terse_mode"], "ultra");
        assert_eq!(cfg_lock.read().await.routing.terse_mode, "ultra");
        assert!(
            EquinoxConfig::quota_cache_epoch() > ep_before,
            "Real `set_terse_mode` setter MUST advance quota cache epoch atomically!"
        );

        let mut stale_published = false;
        assert!(
            !EquinoxConfig::publish_if_quota_epoch(ep_before, || {
                stale_published = true;
            }),
            "Pre-setter in-flight economics computation MUST NOT republish stale terse-mode cache!"
        );
        assert!(!stale_published);
        assert!(std::fs::read_to_string(&proto_md).unwrap().contains(TERSE_BEGIN));
        let ev = rx.try_recv().expect("SSE setup_updated must be emitted");
        assert!(ev.contains("\"terse_mode\":\"ultra\""));

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn magnitude_cycle2_dual_lane_validation_and_uninstall_guard() {
        let dir = std::env::temp_dir().join(format!("eq_mag_c2_setup_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("setup.db")).unwrap();
        let mut init_cfg = EquinoxConfig::default();
        init_cfg.local_engine.endpoint = "http://127.0.0.1:11434/v1".into();
        init_cfg.local_engine.model = "granite4:tiny-h".into();
        init_cfg.local_engine.api_key = Some("sk-secret-primary".into());
        let engine = LocalEngineManager::new(&init_cfg.local_engine);
        let cfg_lock = Arc::new(RwLock::new(init_cfg));
        let (tx, _rx) = broadcast::channel(8);

        // H-01: Reject non-loopback local preset & userinfo/query URLs!
        let err_remote = configure_dual_lane(
            &cfg_lock,
            &engine,
            &tx,
            DualLaneConfigReq {
                primary_endpoint: None,
                primary_model: None,
                coder_model: Some("qwen3-coder-30b-a3b".into()),
                coder_endpoint: Some("https://evil.example.com/inference/v1".into()),
                coder_backend: Some("magnitude".into()),
                clear_coder_lane: false,
                allow_remote_endpoint: false,
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err_remote.contains("loopback"), "H-01: remote preset MUST be rejected, got: {err_remote}");

        // M-06: Reject contradictory backend vs endpoint (magnitude on :11434)!
        let err_mismatch = configure_dual_lane(
            &cfg_lock,
            &engine,
            &tx,
            DualLaneConfigReq {
                primary_endpoint: None,
                primary_model: None,
                coder_model: Some("qwen3-coder-30b-a3b".into()),
                coder_endpoint: Some("http://127.0.0.1:11434/v1".into()),
                coder_backend: Some("magnitude".into()),
                clear_coder_lane: false,
                allow_remote_endpoint: false,
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err_mismatch.contains("Inconsistência"), "M-06: mismatch MUST be rejected, got: {err_mismatch}");

        // M-06: Switching backend without supplying endpoint updates endpoint cleanly (llama-server -> :8080/v1)!
        let saved_mag = configure_dual_lane(
            &cfg_lock,
            &engine,
            &tx,
            DualLaneConfigReq {
                primary_endpoint: None,
                primary_model: None,
                coder_model: Some("qwen3-coder-30b-a3b".into()),
                coder_endpoint: None,
                coder_backend: Some("magnitude".into()),
                clear_coder_lane: false,
                allow_remote_endpoint: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(saved_mag.coder_endpoint.as_deref(), Some("http://127.0.0.1:10100/inference/v1"));
        let red_mag_json = serde_json::to_value(saved_mag.redacted_for_api()).unwrap();
        assert!(
            red_mag_json.get("api_key").is_none() && red_mag_json.get("coder_api_key").is_none(),
            "H-01 + L-01: PublicLocalEngineConfig MUST structurally omit credentials!"
        );
        assert_eq!(saved_mag.for_coder_role().api_key, None, "H-01: primary secret must not cross to Magnitude!");

        let saved_llama = configure_dual_lane(
            &cfg_lock,
            &engine,
            &tx,
            DualLaneConfigReq {
                primary_endpoint: None,
                primary_model: None,
                coder_model: Some("qwen-local".into()),
                coder_endpoint: None,
                coder_backend: Some("llama-server".into()),
                clear_coder_lane: false,
                allow_remote_endpoint: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            saved_llama.coder_endpoint.as_deref(),
            Some("http://127.0.0.1:8080/v1"),
            "M-06: switching coder_backend without coder_endpoint MUST replace stale Magnitude endpoint!"
        );

        // H-05: Uninstalling a Magnitude catalog entry OR backend="magnitude" MUST fail server-side without hitting Ollama!
        let err_uninst1 = uninstall_model_with_backend(
            "qwen3-coder-30b-a3b",
            Some("magnitude"),
            None,
            cfg_lock.clone(),
            engine.clone(),
            db.clone(),
            tx.clone(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err_uninst1.contains("Magnitude"), "H-05: got {err_uninst1}");

        let err_uninst2 = uninstall_model_with_backend(
            "qwen3-coder-30b-a3b-magnitude",
            None,
            None,
            cfg_lock.clone(),
            engine.clone(),
            db.clone(),
            tx.clone(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err_uninst2.contains("Magnitude"), "H-05: catalog Magnitude model MUST be blocked from Ollama delete, got {err_uninst2}");

        // M-03: Switching from a preset (`llama-server`) to `custom` without an explicit `coder_endpoint` MUST fail!
        let err_custom_inherit = configure_dual_lane(
            &cfg_lock,
            &engine,
            &tx,
            DualLaneConfigReq {
                primary_endpoint: None,
                primary_model: None,
                coder_model: Some("custom-m".into()),
                coder_endpoint: None,
                coder_backend: Some("custom".into()),
                clear_coder_lane: false,
                allow_remote_endpoint: false,
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err_custom_inherit.contains("coder_endpoint"),
            "M-03: switching preset -> custom without explicit endpoint MUST fail, got: {err_custom_inherit}"
        );

        // C2-H06: Studio Magnitude catalog activation with `qwen3-coder-30b-a3b-magnitude` + `backend="magnitude"`
        // MUST resolve and persist runtime `source_ref` (`qwen3-coder-30b-a3b`), NEVER the catalog ID suffix!
        let job_lock = Arc::new(RwLock::new(InstallJobState {
            state: "running".into(),
            percent: 42,
            step: "Baixando outro modelo…".into(),
            message: "Download em andamento".into(),
            job_id: 999,
            instance_id: daemon_instance_id(),
            revision: next_install_revision(),
            outcome_code: None,
            model_name: None,
            backend: None,
        }));
        let act_res = install_or_activate_model_with_backend(
            "qwen3-coder-30b-a3b-magnitude",
            Some("magnitude"),
            None,
            cfg_lock.clone(),
            engine.clone(),
            job_lock.clone(),
            db.clone(),
            tx.clone(),
        )
        .await
        .unwrap();
        assert_eq!(act_res.state, "done");
        assert_eq!(
            cfg_lock.read().await.local_engine.coder_model.as_deref(),
            Some("qwen3-coder-30b-a3b"),
            "C2-H06: Magnitude catalog activation MUST save executable runtime `source_ref`, NOT catalog ID!"
        );
        // C2-M11: Instant activation MUST NOT overwrite an unrelated running download job!
        assert_eq!(
            job_lock.read().await.state,
            "running",
            "C2-M11: Instant Dual-Lane activation MUST NOT clobber an active download job!"
        );

        // C2-H06 End-to-End: Studio Magnitude catalog activation -> `for_coder_role()` -> live inference
        // against a mock Magnitude server advertising `qwen3-coder-30b-a3b` succeeds with runtime ID!
        {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mag_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mag_addr = mag_listener.local_addr().unwrap();
            let mag_srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = mag_listener.accept().await else {
                        break;
                    };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let body = if req.starts_with("GET /inference/v1/models") {
                            r#"{"data":[{"id":"qwen3-coder-30b-a3b"}]}"#
                        } else {
                            assert!(
                                req.contains("\"qwen3-coder-30b-a3b\"") && !req.contains("-magnitude"),
                                "C2-H06: inference request MUST use runtime model ID without `-magnitude` suffix!"
                            );
                            r#"{"choices":[{"message":{"role":"assistant","content":"mag-coder-ok"}}],"usage":{"prompt_tokens":3,"completion_tokens":3}}"#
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
            let mock_mag_ep = format!("http://{}/inference/v1", mag_addr);
            let act_e2e = install_or_activate_model_with_backend(
                "qwen3-coder-30b-a3b-magnitude",
                Some("magnitude"),
                Some(&mock_mag_ep),
                cfg_lock.clone(),
                engine.clone(),
                job_lock.clone(),
                db.clone(),
                tx.clone(),
            )
            .await
            .unwrap();
            assert_eq!(act_e2e.state, "done");
            let coder_cfg = cfg_lock.read().await.local_engine.for_coder_role();
            assert_eq!(coder_cfg.model, "qwen3-coder-30b-a3b");
            let test_eng = crate::llm::LocalEngineManager::new_for_test(&coder_cfg, Some(24_576), None);
            let msgs = vec![json!({"role": "user", "content": "ping"})];
            let reply = test_eng
                .chat_pinned_local(&coder_cfg, &msgs, None, 0.1, 32)
                .await
                .unwrap();
            assert_eq!(reply.content, "mag-coder-ok");
            assert_eq!(reply.model, "qwen3-coder-30b-a3b");
            mag_srv.abort();
        }

        // C2-H07: Exhaustive uninstall allowlist, exact tag resolution & no `fable-5` substring hijack!
        assert!(parse_uninstall_backend_hint(Some("bogus_backend")).is_err());
        assert!(parse_uninstall_backend_hint(Some("magnitude")).is_err());
        assert!(parse_uninstall_backend_hint(Some("lm-studio")).is_err());
        assert_eq!(
            resolve_exact_ollama_uninstall_tag(
                &["qwen3:8b".into(), "qwen3:14b".into()],
                "qwen3",
                "qwen3"
            )
            .is_err(),
            true,
            "C2-H07: Ambiguous prefix matching multiple Ollama tags MUST fail closed!"
        );
        assert!(
            resolve_exact_ollama_uninstall_tag(&["granite4:tiny-h".into()], "missing:7b", "missing:7b").is_err(),
            "C2-H07: Nonexistent Ollama model MUST fail instead of deleting blindly!"
        );
        assert_eq!(
            resolve_exact_ollama_uninstall_tag(&["granite4:tiny-h".into()], "granite4:tiny-h", "granite4:tiny-h").unwrap(),
            "granite4:tiny-h"
        );
        // C2-M04: Contradictory port+path (`:11434/inference/v1`) with `backend="magnitude"` MUST be rejected!
        assert!(validate_backend_endpoint_consistency("magnitude", "http://127.0.0.1:11434/inference/v1").is_err());

        // H-06 (Cycle 4): Uninstalling an Ollama model on a specific loopback origin MUST delete on that
        // exact origin and MUST NOT clear an unrelated external primary sharing the same model name!
        {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let del_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let del_addr = del_listener.local_addr().unwrap();
            let deleted_model = Arc::new(std::sync::Mutex::new(String::new()));
            let del_c = deleted_model.clone();
            let del_srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = del_listener.accept().await else {
                        break;
                    };
                    let dc = del_c.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let body = if req.starts_with("GET /api/tags") {
                            r#"{"models":[{"name":"shared-model:latest"}]}"#
                        } else if req.starts_with("DELETE /api/delete") {
                            *dc.lock().unwrap() = req.clone();
                            r#"{"status":"ok"}"#
                        } else {
                            r#"{}"#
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
            let mut ext_cfg = EquinoxConfig::default();
            ext_cfg.local_engine.mode = "external".into();
            ext_cfg.local_engine.endpoint = "https://external-host.example/v1".into();
            ext_cfg.local_engine.model = "shared-model:latest".into();
            ext_cfg.local_engine.api_key = Some("sk-ext-keep".into());
            let ext_cfg_lock = Arc::new(RwLock::new(ext_cfg));
            let mock_ollama_ep = format!("http://{}/v1", del_addr);
            let res = uninstall_model_with_backend(
                "shared-model:latest",
                Some("ollama"),
                Some(&mock_ollama_ep),
                ext_cfg_lock.clone(),
                engine.clone(),
                db.clone(),
                tx.clone(),
            )
            .await
            .unwrap();
            assert_eq!(res["ok"], json!(true));
            assert!(
                deleted_model.lock().unwrap().contains("shared-model:latest"),
                "H-06: DELETE MUST target exact submitted Ollama origin!"
            );
            let after = ext_cfg_lock.read().await;
            assert_eq!(
                after.local_engine.model, "shared-model:latest",
                "H-06: Uninstalling an Ollama model MUST NOT clear an unrelated external primary sharing the same model name!"
            );
            assert_eq!(after.local_engine.endpoint, "https://external-host.example/v1");
            assert_eq!(after.local_engine.api_key.as_deref(), Some("sk-ext-keep"));
            del_srv.abort();
        }

        // M-10 (Cycle 4): Interrupted Ollama NDJSON pull stream (progress frame without `status: "success"`)
        // MUST fail with `state == "error"` and NEVER activate the incomplete model!
        {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let pull_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let pull_addr = pull_listener.local_addr().unwrap();
            let pull_srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = pull_listener.accept().await else {
                        break;
                    };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        if req.starts_with("GET /api/tags") {
                            let body = r#"{"models":[]}"#;
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        } else if req.starts_with("POST /api/pull") {
                            let body = "{\"status\":\"downloading\",\"total\":100,\"completed\":40}\n";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        }
                    });
                }
            });
            let mut pull_cfg = EquinoxConfig::default();
            pull_cfg.local_engine.endpoint = format!("http://{}/v1", pull_addr);
            pull_cfg.local_engine.model = "original-model:latest".into();
            let pull_cfg_lock = Arc::new(RwLock::new(pull_cfg));
            let pull_job = Arc::new(RwLock::new(InstallJobState::default()));
            let pull_ep = format!("http://{}/v1", pull_addr);
            let started = install_or_activate_model_with_backend(
                "incomplete-pull-model:7b",
                Some("ollama"),
                Some(&pull_ep),
                pull_cfg_lock.clone(),
                engine.clone(),
                pull_job.clone(),
                db.clone(),
                tx.clone(),
            )
            .await
            .unwrap();
            assert_eq!(started.state, "running");
            for _ in 0..40 {
                if pull_job.read().await.state != "running" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            assert_eq!(
                pull_job.read().await.state,
                "error",
                "M-10: Pull ending without `status == success` MUST fail closed!"
            );
            assert_eq!(
                pull_cfg_lock.read().await.local_engine.model,
                "original-model:latest",
                "M-10: Incomplete pull MUST NOT activate the model!"
            );
            pull_srv.abort();
        }

        // H-06 (Cycle 5): Component-aware path containment MUST reject sibling `qwen4-fable5-backup`
        // AND external `/other/models/qwen4-fable5/`!
        let root_q4 = std::path::Path::new("C:/Users/Test/.equinox/models/qwen4-fable5");
        assert!(is_path_inside_dir(
            std::path::Path::new("C:/Users/Test/.equinox/models/qwen4-fable5/model.gguf"),
            root_q4
        ));
        assert!(
            !is_path_inside_dir(
                std::path::Path::new("C:/Users/Test/.equinox/models/qwen4-fable5-backup/model.gguf"),
                root_q4
            ),
            "H-06: Sibling directory `qwen4-fable5-backup` MUST NOT match `qwen4-fable5`!"
        );
        assert!(
            !is_path_inside_dir(
                std::path::Path::new("D:/Backup/models/qwen4-fable5/model.gguf"),
                root_q4
            ),
            "H-06: Identically named directory outside Equinox root MUST NOT match!"
        );

        // M-10 (Cycle 7): Strengthened 5-case pull validation regressions where post-pull `/api/tags`
        // ACTUALLY advertises the exact requested model AFTER pull — proving failure comes strictly
        // from NDJSON terminal/structural/size/error validation (NOT missing inventory)!
        for (case_name, pull_body, expected_err_sub) in [
            (
                "nonterminal_status",
                "{\"status\":\"success\"}\n{\"status\":\"pulling manifest\"}\n".to_string(),
                "continuou após frame terminal",
            ),
            (
                "statusless_trailing_object",
                "{\"status\":\"success\"}\n{}\n".to_string(),
                "continuou após frame terminal",
            ),
            (
                "contradictory_non_string_error_object",
                "{\"status\":\"success\",\"error\":{\"message\":\"pull failed\"}}\n".to_string(),
                "Erro no Ollama",
            ),
            (
                "interrupted_then_second_success",
                "{\"status\":\"success\"}\n{\"status\":\"pulling manifest\"}\n{\"status\":\"success\"}\n".to_string(),
                "continuou após frame terminal",
            ),
            (
                "oversized_trailing_no_newline",
                format!("{{\"status\":\"{}\"}}", "x".repeat(70_000)),
                "64 KiB",
            ),
        ] {
            use std::sync::atomic::AtomicBool;
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let pulled = Arc::new(AtomicBool::new(false));
            let pulled_c = pulled.clone();
            let body_c = pull_body.clone();
            let nt_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let nt_addr = nt_listener.local_addr().unwrap();
            let nt_srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = nt_listener.accept().await else {
                        break;
                    };
                    let p_flag = pulled_c.clone();
                    let p_body = body_c.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        if req.starts_with("GET /api/tags") {
                            let body = if p_flag.load(Ordering::SeqCst) {
                                r#"{"models":[{"name":"nonterm-model:7b"}]}"#
                            } else {
                                r#"{"models":[]}"#
                            };
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        } else if req.starts_with("POST /api/pull") {
                            p_flag.store(true, Ordering::SeqCst);
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\n\r\n{}",
                                p_body.len(),
                                p_body
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        }
                    });
                }
            });
            let mut nt_cfg = EquinoxConfig::default();
            nt_cfg.local_engine.endpoint = format!("http://{}/v1", nt_addr);
            nt_cfg.local_engine.model = "keep-me:latest".into();
            let nt_cfg_lock = Arc::new(RwLock::new(nt_cfg));
            let nt_job = Arc::new(RwLock::new(InstallJobState::default()));
            let nt_ep = format!("http://{}/v1", nt_addr);
            let started = install_or_activate_model_with_backend(
                "nonterm-model:7b",
                Some("ollama"),
                Some(&nt_ep),
                nt_cfg_lock.clone(),
                engine.clone(),
                nt_job.clone(),
                db.clone(),
                tx.clone(),
            )
            .await
            .unwrap();
            assert_eq!(started.state, "running");
            for _ in 0..40 {
                if nt_job.read().await.state != "running" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            let final_job = nt_job.read().await.clone();
            assert_eq!(
                final_job.state, "error",
                "M-10 ({case_name}): Invalid pull stream MUST fail closed!"
            );
            assert!(
                final_job.message.contains(expected_err_sub),
                "M-10 ({case_name}): Expected `{expected_err_sub}` in error message, got: {}",
                final_job.message
            );
            assert_eq!(nt_cfg_lock.read().await.local_engine.model, "keep-me:latest");
            nt_srv.abort();
        }

        // H-01 (Cycle 6): Onboarding Magnitude probe MUST NOT disclose pre-existing `coder_api_key`
        // or `api_key` from another origin in the outgoing HTTP `Authorization` header!
        {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let seen_auth = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let seen_auth_c = seen_auth.clone();
            let mag_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mag_addr = mag_listener.local_addr().unwrap();
            let mag_srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = mag_listener.accept().await else { break };
                    let sa = seen_auth_c.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        for line in req.lines() {
                            if line.to_ascii_lowercase().starts_with("authorization:") {
                                sa.lock().unwrap().push(line.to_string());
                            }
                        }
                        let body = r#"{"data":[{"id":"qwen3-coder-30b-a3b"}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });
            let mut le = EquinoxConfig::default().local_engine;
            le.endpoint = "https://primary.example/v1".into();
            le.api_key = Some("sk-primary-secret".into());
            le.coder_endpoint = Some("http://127.0.0.1:19999/v1".into());
            le.coder_api_key = Some("sk-coder-secret-leak".into());
            let mock_mag_ep = format!("http://{mag_addr}/inference/v1");
            let found = probe_magnitude_for_onboarding(&le, &mock_mag_ep).await;
            assert!(found.is_some(), "H-01: Expected mock Magnitude probe to succeed!");
            assert!(
                seen_auth.lock().unwrap().is_empty(),
                "H-01: Onboarding Magnitude probe leaked Authorization header! seen={:?}",
                seen_auth.lock().unwrap()
            );
            mag_srv.abort();
        }

        // H-06 (Cycle 6): Managed Qwen4 uninstall MUST preserve an independently operated coder
        // llama-server on another port (including its endpoint, model, and coder_api_key), while
        // clearing a coder lane that actually targeted the removed managed installation!
        {
            let models_dir = dir.join("models").join("qwen4-fable5");
            let mut le = EquinoxConfig::default().local_engine;
            le.mode = "managed_llama_server".into();
            le.endpoint = "http://127.0.0.1:8080/v1".into();
            le.model = "Qwen4-35B-A3B-Fable-5-Coding-Distilled".into();
            le.model_path = Some(models_dir.join("qwen4-fable5.gguf").to_string_lossy().to_string());
            le.coder_backend = Some("llama-server".into());
            le.coder_endpoint = Some("http://127.0.0.1:18080/v1".into());
            le.coder_model = Some("Qwen4-35B-A3B-Fable-5-Coding-Distilled".into());
            le.coder_api_key = Some("sk-independent-llama".into());

            let cleared_primary = reconcile_managed_qwen4_uninstall_config(
                &mut le,
                &models_dir,
                Some("http://127.0.0.1:8080/v1"),
            );
            assert!(cleared_primary);
            assert_eq!(
                le.coder_endpoint.as_deref(),
                Some("http://127.0.0.1:18080/v1"),
                "H-06: Independent coder llama-server on :18080 MUST NOT be erased!"
            );
            assert_eq!(
                le.coder_api_key.as_deref(),
                Some("sk-independent-llama"),
                "H-06: Independent coder credential MUST be preserved!"
            );

            // Contrast: coder targeting the SAME managed :8080 installation IS cleared!
            let mut le_same = EquinoxConfig::default().local_engine;
            le_same.mode = "managed_llama_server".into();
            le_same.endpoint = "http://127.0.0.1:8080/v1".into();
            le_same.model_path = Some(models_dir.join("qwen4-fable5.gguf").to_string_lossy().to_string());
            le_same.coder_backend = Some("llama-server".into());
            le_same.coder_endpoint = Some("http://127.0.0.1:8080/v1".into());
            le_same.coder_model = Some("Qwen4-35B-A3B-Fable-5-Coding-Distilled".into());
            reconcile_managed_qwen4_uninstall_config(
                &mut le_same,
                &models_dir,
                Some("http://127.0.0.1:8080/v1"),
            );
            assert_eq!(
                le_same.coder_endpoint, None,
                "H-06: Coder targeting the deleted managed :8080 installation SHOULD be cleared!"
            );
        }

        // M-06 + N-M01 + L-04 (Cycle 6):
        // - LM Studio winner sharing `qwen3-coder-30b-a3b` saves `coder_backend = "lm-studio"` AND
        //   MUST NOT mark the Magnitude catalog entry as `active`!
        // - Online Magnitude WITHOUT model returns `outcome_code = "magnitude_model_missing"` (NOT offline)!
        {
            let lm_job = Arc::new(RwLock::new(InstallJobState::default()));
            let _ = install_or_activate_model_with_backend(
                "qwen3-coder-30b-a3b",
                Some("lm-studio"),
                Some("http://127.0.0.1:1234/v1"),
                cfg_lock.clone(),
                engine.clone(),
                lm_job.clone(),
                db.clone(),
                tx.clone(),
            )
            .await
            .unwrap();
            assert_eq!(
                cfg_lock.read().await.local_engine.coder_backend.as_deref(),
                Some("lm-studio"),
                "M-06: LM Studio winner sharing a Magnitude source_ref MUST NOT route to Magnitude!"
            );

            // N-M01: Catalog active state MUST distinguish LM Studio vs Magnitude for identical model names!
            let desktop = config::HardwareProfile {
                os: "windows".into(),
                arch: "x86_64".into(),
                cpu_brand: "Test CPU".into(),
                cpu_cores: 16,
                ram_total_mb: 65_536,
                ram_available_mb: 32_768,
                equinox_rss_mb: 80.0,
                gpu: Some(config::GpuInfo {
                    name: "RTX 4080 16GB".into(),
                    vram_total_mb: 16_384,
                    vram_used_mb: 1024,
                    vram_free_mb: 15_360,
                    utilization_pct: 5,
                }),
                recommended_quant: "Q4_K_M".into(),
                recommended_note: String::new(),
            };
            let cat_lm = catalog::recommend_for_hardware_with_backend_identity(
                &desktop,
                "coding",
                &["granite4:tiny-h".into()],
                &["qwen3-coder-30b-a3b".into()],
                &[("ollama", "granite4:tiny-h"), ("lm-studio", "qwen3-coder-30b-a3b")],
                false,
            );
            let mag_row_lm = cat_lm
                .models
                .iter()
                .find(|m| m.install_method == "magnitude" && m.source_ref == "qwen3-coder-30b-a3b")
                .unwrap();
            assert!(
                !mag_row_lm.active,
                "N-M01: Active LM Studio model MUST NOT mark Magnitude catalog entry as active!"
            );
            let cat_mag = catalog::recommend_for_hardware_with_backend_identity(
                &desktop,
                "coding",
                &["granite4:tiny-h".into()],
                &["qwen3-coder-30b-a3b".into()],
                &[("ollama", "granite4:tiny-h"), ("magnitude", "qwen3-coder-30b-a3b")],
                false,
            );
            let mag_row_ok = cat_mag
                .models
                .iter()
                .find(|m| m.install_method == "magnitude" && m.source_ref == "qwen3-coder-30b-a3b")
                .unwrap();
            assert!(
                mag_row_ok.active,
                "N-M01: Active Magnitude model MUST mark Magnitude catalog entry as active!"
            );

            // L-04: Online Magnitude without requested model MUST emit `outcome_code = "magnitude_model_missing"`!
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mag_miss_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mag_miss_addr = mag_miss_listener.local_addr().unwrap();
            let mag_miss_srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = mag_miss_listener.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        let body = r#"{"data":[{"id":"other-model"}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });
            let miss_ep = format!("http://{mag_miss_addr}/inference/v1");
            let miss_res = install_or_activate_model_with_backend(
                "qwen3-coder-30b-a3b-magnitude",
                Some("magnitude"),
                Some(&miss_ep),
                cfg_lock.clone(),
                engine.clone(),
                Arc::new(RwLock::new(InstallJobState::default())),
                db.clone(),
                tx.clone(),
            )
            .await
            .unwrap();
            assert_eq!(
                miss_res.outcome_code.as_deref(),
                Some("magnitude_model_missing"),
                "L-04: Online Magnitude missing model MUST return structured outcome_code `magnitude_model_missing`!"
            );
            assert!(
                !miss_res.instance_id.is_empty() && miss_res.revision > 0,
                "M-08: Instant activations MUST carry durable daemon instance_id & monotonic revision!"
            );
            mag_miss_srv.abort();
        }

        // N-M01 + N-M05 (Cycle 7):
        // - `collect_active_catalog_targets` excludes LM Studio `hf.co/...` from active Ollama list AND
        //   preserves BOTH Ollama models when dual-lane runs two distinct Ollama models!
        // - `is_default_ollama_installation_origin` rejects secondary `127.0.0.2:11434`!
        {
            let mut lm_hf_cfg = EquinoxConfig::default();
            lm_hf_cfg.local_engine.set_primary_endpoint_with_backend(
                "http://127.0.0.1:1234/v1".into(),
                Some("external"),
                Some("lm-studio"),
            );
            lm_hf_cfg.local_engine.model = "hf.co/organization/model-GGUF".into();
            let fake_st = crate::llm::EngineRuntimeStatus {
                status: "ready".into(),
                mode: "external".into(),
                active_endpoint: "http://127.0.0.1:1234/v1".into(),
                active_model: "hf.co/organization/model-GGUF".into(),
                coder_ready: true,
                coder_online: true,
                coder_model_present: true,
                coder_lazy_load_capable: false,
                managed_pid: None,
                idle_seconds: None,
                idle_unload_secs: 600,
                ple_configured: false,
                discovered_backends: vec![],
                last_error: None,
            };
            let (_, lm_active_ollama) =
                collect_active_catalog_targets(&lm_hf_cfg, &fake_st, "http://127.0.0.1:11434/v1");
            assert!(
                lm_active_ollama.is_empty(),
                "N-M01: LM Studio hf.co model MUST NOT appear in active_ollama_models! got={lm_active_ollama:?}"
            );

            let mut dual_ol_cfg = EquinoxConfig::default();
            dual_ol_cfg.local_engine.set_primary_endpoint_with_backend(
                "http://127.0.0.1:11434/v1".into(),
                Some("auto"),
                Some("ollama"),
            );
            dual_ol_cfg.local_engine.model = "granite4:tiny-h".into();
            dual_ol_cfg.local_engine.coder_model = Some("qwen2.5-coder:14b".into());
            let fake_st_ol = crate::llm::EngineRuntimeStatus {
                active_endpoint: "http://127.0.0.1:11434/v1".into(),
                active_model: "granite4:tiny-h".into(),
                ..fake_st
            };
            let (_, dual_ol_active) =
                collect_active_catalog_targets(&dual_ol_cfg, &fake_st_ol, "http://127.0.0.1:11434/v1");
            assert_eq!(
                dual_ol_active,
                vec!["granite4:tiny-h".to_string(), "qwen2.5-coder:14b".to_string()],
                "N-M01: Dual-lane with two distinct Ollama models MUST preserve BOTH active Ollama identities!"
            );

            // N-M05: Secondary loopback alias `127.0.0.2:11434` MUST NOT be treated as default filesystem install!
            assert!(is_default_ollama_installation_origin("http://127.0.0.1:11434"));
            assert!(is_default_ollama_installation_origin("http://localhost:11434"));
            assert!(is_default_ollama_installation_origin("http://[::1]:11434"));
            assert!(
                !is_default_ollama_installation_origin("http://127.0.0.2:11434"),
                "N-M05: Secondary 127.0.0.2:11434 MUST NOT scan local default ~/.ollama manifests!"
            );
            assert!(!is_default_ollama_installation_origin("http://127.0.0.1:11435"));
            assert!(
                !is_default_ollama_installation_origin("http://127.0.0.1:11434/Team"),
                "H5: Path-prefixed gateway MUST NOT be classified as default local Ollama installation!"
            );
        }

        // Cycle 8 H5: Path-prefixed Ollama uninstall (`http://127.0.0.1:<port>/Team/v1` vs root `/v1`)
        // MUST query `/Team/api/tags`, delete via `/Team/api/delete`, send ZERO requests to root `/api/delete`,
        // AND preserve an independent primary model configured on root `/v1`!
        {
            use std::sync::atomic::AtomicUsize;
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let team_delete_hits = Arc::new(AtomicUsize::new(0));
            let root_delete_hits = Arc::new(AtomicUsize::new(0));
            let td_c = team_delete_hits.clone();
            let rd_c = root_delete_hits.clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    let td_c = td_c.clone();
                    let rd_c = rd_c.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let first = req.lines().next().unwrap_or("");
                        let resp = if first.starts_with("GET /Team/api/tags") {
                            let body = r#"{"models":[{"name":"shared-coder:7b"}]}"#;
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            )
                        } else if first.starts_with("DELETE /Team/api/delete") {
                            td_c.fetch_add(1, Ordering::SeqCst);
                            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_string()
                        } else if first.starts_with("DELETE /api/delete") {
                            rd_c.fetch_add(1, Ordering::SeqCst);
                            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_string()
                        } else {
                            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string()
                        };
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });

            let mut h5_cfg = EquinoxConfig::default();
            // Primary points to root `/v1`, Coder points to `/Team/v1` (both using `shared-coder:7b`)
            h5_cfg.local_engine.set_primary_endpoint_with_backend(
                format!("http://{addr}/v1"),
                Some("auto"),
                Some("ollama"),
            );
            h5_cfg.local_engine.model = "shared-coder:7b".into();
            h5_cfg.local_engine.coder_endpoint = Some(format!("http://{addr}/Team/v1"));
            h5_cfg.local_engine.coder_backend = Some("ollama".into());
            h5_cfg.local_engine.coder_model = Some("shared-coder:7b".into());

            let h5_cfg_lock = Arc::new(RwLock::new(h5_cfg.clone()));
            let h5_eng = LocalEngineManager::new_for_test(&h5_cfg.local_engine, Some(16_384), None);
            let _ = uninstall_model_with_backend(
                "shared-coder:7b",
                Some("ollama"),
                Some(&format!("http://{addr}/Team/v1")),
                h5_cfg_lock.clone(),
                h5_eng,
                db.clone(),
                tx.clone(),
            )
            .await
            .unwrap();
            assert_eq!(
                team_delete_hits.load(Ordering::SeqCst),
                1,
                "H5: Prefixed Ollama uninstall MUST send DELETE to `/Team/api/delete`!"
            );
            assert_eq!(
                root_delete_hits.load(Ordering::SeqCst),
                0,
                "H5: Prefixed Ollama uninstall MUST NEVER send DELETE to root `/api/delete`!"
            );
            let after_h5 = h5_cfg_lock.read().await;
            assert_eq!(
                after_h5.local_engine.model, "shared-coder:7b",
                "H5: Deleting from `/Team/v1` MUST NOT clear primary model on root `/v1`!"
            );
            assert_eq!(
                after_h5.local_engine.coder_model, None,
                "H5: Deleting from `/Team/v1` SHOULD clear the matching `/Team/v1` coder lane!"
            );
            srv.abort();
        }

        // Cycle 8 M4 (Out-of-order concurrent instant activations):
        // Activation A commits (`gen_a`), pauses, Activation B commits (`gen_b`) & publishes ->
        // Activation A resumes late and MUST NOT overwrite B in shared `InstallJobState`!
        {
            let m4_job = Arc::new(RwLock::new(InstallJobState::default()));
            let gen_a = next_activation_generation();
            let gen_b = next_activation_generation();
            let mut done_b = InstallJobState {
                state: "done".into(),
                percent: 100,
                step: "B ready".into(),
                message: "Model B".into(),
                job_id: 0,
                instance_id: String::new(),
                revision: 0,
                outcome_code: Some("ollama_activated".into()),
                model_name: Some("model-b".into()),
                backend: Some("ollama".into()),
            };
            assert!(
                publish_instant_activation_result(&m4_job, &tx, &mut done_b, gen_b).await,
                "M4: Latest activation B MUST publish!"
            );
            let rev_b = m4_job.read().await.revision;
            let mut done_a = InstallJobState {
                state: "done".into(),
                percent: 100,
                step: "A ready".into(),
                message: "Model A (stale)".into(),
                job_id: 0,
                instance_id: String::new(),
                revision: 0,
                outcome_code: Some("ollama_activated".into()),
                model_name: Some("model-a".into()),
                backend: Some("ollama".into()),
            };
            assert!(
                !publish_instant_activation_result(&m4_job, &tx, &mut done_a, gen_a).await,
                "M4: Superseded activation A MUST NOT publish over newer activation B!"
            );
            let cur = m4_job.read().await;
            assert_eq!(cur.model_name.as_deref(), Some("model-b"));
            assert_eq!(cur.revision, rev_b);
        }

        // Cycle 8 L3 (Strict raw-byte NDJSON framing: split multibyte UTF-8 succeeds; invalid UTF-8 rejected!):
        {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            // Case 1: Split multibyte UTF-8 (`é` = 0xC3 0xA9) across two TCP writes + terminal success -> SUCCEEDS!
            let ok_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let ok_addr = ok_listener.local_addr().unwrap();
            let ok_pulled = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let ok_pulled_c = ok_pulled.clone();
            let ok_srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = ok_listener.accept().await else { break };
                    let p_c = ok_pulled_c.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        if req.starts_with("GET /api/tags") {
                            let body = if p_c.load(Ordering::SeqCst) {
                                r#"{"models":[{"name":"utf8-ok:latest"}]}"#
                            } else {
                                r#"{"models":[]}"#
                            };
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        } else if req.starts_with("POST /api/pull") {
                            p_c.store(true, Ordering::SeqCst);
                            let _ = sock
                                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: application/x-ndjson\r\n\r\n")
                                .await;
                            // Split `café` (`0xC3` in chunk 1, `0xA9` in chunk 2)
                            let c1: &[u8] = b"{\"status\":\"caf\xC3";
                            let c2: &[u8] = b"\xA9\"}\n{\"status\":\"success\"}\n";
                            let _ = sock.write_all(format!("{:x}\r\n", c1.len()).as_bytes()).await;
                            let _ = sock.write_all(c1).await;
                            let _ = sock.write_all(b"\r\n").await;
                            let _ = sock.flush().await;
                            tokio::time::sleep(Duration::from_millis(20)).await;
                            let _ = sock.write_all(format!("{:x}\r\n", c2.len()).as_bytes()).await;
                            let _ = sock.write_all(c2).await;
                            let _ = sock.write_all(b"\r\n0\r\n\r\n").await;
                        }
                    });
                }
            });
            let l3_cfg = EquinoxConfig::default();
            let l3_lock = Arc::new(RwLock::new(l3_cfg.clone()));
            let l3_eng = LocalEngineManager::new_for_test(&l3_cfg.local_engine, Some(16_384), None);
            let l3_job = Arc::new(RwLock::new(InstallJobState::default()));
            let _ = install_or_activate_model_with_backend(
                "utf8-ok:latest",
                Some("ollama"),
                Some(&format!("http://{ok_addr}/v1")),
                l3_lock.clone(),
                l3_eng.clone(),
                l3_job.clone(),
                db.clone(),
                tx.clone(),
            )
            .await
            .unwrap();
            for _ in 0..40 {
                if l3_job.read().await.state != "running" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert_eq!(
                l3_job.read().await.state,
                "done",
                "L3: Valid multibyte UTF-8 split across chunks MUST succeed cleanly! state={:?}",
                *l3_job.read().await
            );
            ok_srv.abort();

            // Case 2: Invalid raw UTF-8 byte `0xFF` inside NDJSON frame MUST fail closed!
            let bad_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let bad_addr = bad_listener.local_addr().unwrap();
            let bad_srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = bad_listener.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        if req.starts_with("GET /api/tags") {
                            let body = r#"{"models":[]}"#;
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        } else if req.starts_with("POST /api/pull") {
                            let mut payload: Vec<u8> = b"{\"status\":\"bad".to_vec();
                            payload.push(0xFF);
                            payload.extend_from_slice(b"\"}\n{\"status\":\"success\"}\n");
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\n\r\n",
                                payload.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(&payload).await;
                        }
                    });
                }
            });
            let bad_job = Arc::new(RwLock::new(InstallJobState::default()));
            let _ = install_or_activate_model_with_backend(
                "utf8-bad:latest",
                Some("ollama"),
                Some(&format!("http://{bad_addr}/v1")),
                l3_lock.clone(),
                l3_eng,
                bad_job.clone(),
                db.clone(),
                tx.clone(),
            )
            .await
            .unwrap();
            for _ in 0..40 {
                if bad_job.read().await.state != "running" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert_eq!(
                bad_job.read().await.state,
                "error",
                "L3: Malformed UTF-8 byte 0xFF in NDJSON pull stream MUST be rejected!"
            );
            bad_srv.abort();
        }

        // Cycle 8 M7 (Live HTTP inventory authoritative over stale manifests; live IPv6 server works directly):
        if let Ok(v6_listener) = tokio::net::TcpListener::bind("[::1]:0").await {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let v6_addr = v6_listener.local_addr().unwrap();
            let v6_srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = v6_listener.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        let body = r#"{"models":[{"name":"ipv6-live-coder:7b"}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });
            let v6_base = format!("http://[::1]:{}", v6_addr.port());
            let v6_models = detect_ollama_models_at(&v6_base).await;
            assert_eq!(
                v6_models,
                vec!["ipv6-live-coder:7b".to_string()],
                "M7: Live IPv6 Ollama server inventory MUST be discovered directly!"
            );
            let v6_cfg = EquinoxConfig::default();
            let v6_lock = Arc::new(RwLock::new(v6_cfg.clone()));
            let v6_eng = LocalEngineManager::new_for_test(&v6_cfg.local_engine, Some(16_384), None);
            let v6_job = Arc::new(RwLock::new(InstallJobState::default()));
            let v6_res = install_or_activate_model_with_backend(
                "ipv6-live-coder:7b",
                Some("ollama"),
                Some(&format!("{v6_base}/v1")),
                v6_lock.clone(),
                v6_eng,
                v6_job,
                db.clone(),
                tx.clone(),
            )
            .await
            .unwrap();
            assert_eq!(v6_res.outcome_code.as_deref(), Some("ollama_activated"));
            assert_eq!(v6_lock.read().await.local_engine.endpoint, format!("{v6_base}/v1"));
            v6_srv.abort();
        }

        // Cycle 9 F-H02 + F-M03 + F-M06 + F-L02 regressions:
        // 1) F-H02: Ambiguous endpoint-less uninstall rejected when multiple or non-default Ollama
        //    endpoints are configured; catalog active matching & target_endpoint preserve endpoint identity!
        {
            let mut amb_cfg = EquinoxConfig::default();
            amb_cfg.local_engine.set_primary_endpoint_with_backend(
                "http://127.0.0.1:11434/v1".into(),
                Some("auto"),
                Some("ollama"),
            );
            amb_cfg.local_engine.model = "shared-coder:7b".into();
            amb_cfg.local_engine.coder_endpoint = Some("http://127.0.0.1:18080/Team/v1".into());
            amb_cfg.local_engine.coder_backend = Some("ollama".into());
            amb_cfg.local_engine.coder_model = Some("shared-coder:7b".into());
            let amb_lock = Arc::new(RwLock::new(amb_cfg.clone()));
            let amb_eng = LocalEngineManager::new_for_test(&amb_cfg.local_engine, Some(16_384), None);
            let amb_err = uninstall_model_with_backend(
                "shared-coder:7b",
                Some("ollama"),
                None,
                amb_lock,
                amb_eng,
                db.clone(),
                tx.clone(),
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(
                amb_err.to_ascii_lowercase().contains("ambígua")
                    || amb_err.to_ascii_lowercase().contains("endpoint"),
                "F-H02: Endpoint-less uninstall with multiple Ollama endpoints MUST be rejected! got: {amb_err}"
            );

            // Single non-default Ollama configured without explicit endpoint_hint MUST ALSO be rejected!
            let mut single_custom = EquinoxConfig::default();
            single_custom.local_engine.set_primary_endpoint_with_backend(
                "http://127.0.0.1:18080/Team/v1".into(),
                Some("auto"),
                Some("ollama"),
            );
            single_custom.local_engine.model = "shared-coder:7b".into();
            let sc_lock = Arc::new(RwLock::new(single_custom.clone()));
            let sc_eng = LocalEngineManager::new_for_test(&single_custom.local_engine, Some(16_384), None);
            let sc_err = uninstall_model_with_backend(
                "shared-coder:7b",
                Some("ollama"),
                None,
                sc_lock,
                sc_eng,
                db.clone(),
                tx.clone(),
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(
                sc_err.to_ascii_lowercase().contains("endpoint"),
                "F-H02: Endpoint-less uninstall with non-default Ollama endpoint MUST be rejected! got: {sc_err}"
            );

            // Endpoint-aware catalog active & target_endpoint stamping:
            let hw_ep = config::HardwareProfile {
                os: "windows".into(),
                arch: "x86_64".into(),
                cpu_brand: "Test CPU".into(),
                cpu_cores: 16,
                ram_total_mb: 65_536,
                ram_available_mb: 32_768,
                equinox_rss_mb: 80.0,
                gpu: Some(config::GpuInfo {
                    name: "RTX 4090 24GB".into(),
                    vram_total_mb: 24_576,
                    vram_used_mb: 1024,
                    vram_free_mb: 23_552,
                    utilization_pct: 5,
                }),
                recommended_quant: "Q4_K_M".into(),
                recommended_note: String::new(),
            };
            let cat_root = catalog::recommend_for_hardware_with_endpoint_identity(
                &hw_ep,
                "coding",
                &["qwen2.5-coder:14b".into()],
                &[],
                &[("ollama", "http://127.0.0.1:18080/Team/v1", "qwen2.5-coder:14b")],
                "http://127.0.0.1:11434/v1",
                "http://127.0.0.1:10100/inference/v1",
                false,
            );
            let card_root = cat_root
                .models
                .iter()
                .find(|m| m.source_ref == "qwen2.5-coder:14b")
                .unwrap();
            assert_eq!(card_root.target_endpoint.as_deref(), Some("http://127.0.0.1:11434/v1"));
            assert!(
                !card_root.active,
                "F-H02: Active model on /Team/v1 MUST NOT mark root :11434/v1 catalog card active!"
            );
            let cat_team = catalog::recommend_for_hardware_with_endpoint_identity(
                &hw_ep,
                "coding",
                &["qwen2.5-coder:14b".into()],
                &[],
                &[("ollama", "http://127.0.0.1:18080/Team/v1", "qwen2.5-coder:14b")],
                "http://127.0.0.1:18080/Team/v1",
                "http://127.0.0.1:10100/inference/v1",
                false,
            );
            let card_team = cat_team
                .models
                .iter()
                .find(|m| m.source_ref == "qwen2.5-coder:14b")
                .unwrap();
            assert_eq!(card_team.target_endpoint.as_deref(), Some("http://127.0.0.1:18080/Team/v1"));
            assert!(
                card_team.active,
                "F-H02: Matching /Team/v1 catalog card SHOULD be marked active!"
            );
        }

        // 2) F-M03 + F-L02: Real competing concurrent activations (slow mock A vs fast mock B) +
        //    no unconditional VRAM mutual-exclusion claim in `magnitude_ready`!
        {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let slow_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let slow_addr = slow_listener.local_addr().unwrap();
            let slow_srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = slow_listener.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        tokio::time::sleep(Duration::from_millis(220)).await;
                        let body = r#"{"data":[{"id":"slow-model-a"}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });
            let fast_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let fast_addr = fast_listener.local_addr().unwrap();
            let fast_srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = fast_listener.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        let body = r#"{"data":[{"id":"fast-model-b"}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });

            let race_cfg = EquinoxConfig::default();
            let race_lock = Arc::new(RwLock::new(race_cfg.clone()));
            let race_eng = LocalEngineManager::new_for_test(&race_cfg.local_engine, Some(24_576), None);
            let race_job = Arc::new(RwLock::new(InstallJobState::default()));

            let slow_ep = format!("http://{slow_addr}/inference/v1");
            let race_lock_a = race_lock.clone();
            let race_eng_a = race_eng.clone();
            let race_job_a = race_job.clone();
            let db_a = db.clone();
            let tx_a = tx.clone();
            let fut_a = tokio::spawn(async move {
                install_or_activate_model_with_backend(
                    "slow-model-a",
                    Some("magnitude"),
                    Some(&slow_ep),
                    race_lock_a,
                    race_eng_a,
                    race_job_a,
                    db_a,
                    tx_a,
                )
                .await
            });
            // Wait long enough for A to commit `cfg_lock` and enter slow `engine.status(&saved)` discovery
            tokio::time::sleep(Duration::from_millis(45)).await;
            let res_b = install_or_activate_model_with_backend(
                "fast-model-b",
                Some("magnitude"),
                Some(&format!("http://{fast_addr}/inference/v1")),
                race_lock.clone(),
                race_eng.clone(),
                race_job.clone(),
                db.clone(),
                tx.clone(),
            )
            .await
            .unwrap();
            let res_a = fut_a.await.unwrap().unwrap();

            // F-L02: Magnitude ready response MUST NOT make an unconditional VRAM mutual-exclusion claim!
            assert_eq!(res_b.outcome_code.as_deref(), Some("magnitude_ready"));
            assert!(
                !res_b.message.to_ascii_lowercase().contains("exclusão mútua"),
                "F-L02: magnitude_ready message MUST NOT claim unconditional VRAM mutual exclusion! got: {}",
                res_b.message
            );
            // F-M03: B wins config & shared job state, AND A's returned HTTP response reports `activation_superseded`!
            assert_eq!(
                res_a.outcome_code.as_deref(),
                Some("activation_superseded"),
                "F-M03: Superseded concurrent activation A MUST return outcome_code=activation_superseded! got: {:?}",
                res_a
            );
            assert!(
                res_a.message.is_empty(),
                "F-M03: Superseded HTTP response should clear stale success message!"
            );
            assert_eq!(race_lock.read().await.local_engine.coder_model.as_deref(), Some("fast-model-b"));
            assert_eq!(race_job.read().await.model_name.as_deref(), Some("fast-model-b"));

            // Also verify `set_job_done_owned` rejects stale download activation generation:
            let dl_job = Arc::new(RwLock::new(InstallJobState {
                state: "running".into(),
                percent: 95,
                step: "downloading".into(),
                message: "dl".into(),
                job_id: 777,
                instance_id: daemon_instance_id(),
                revision: next_install_revision(),
                outcome_code: None,
                model_name: Some("old-dl".into()),
                backend: Some("ollama".into()),
            }));
            let stale_gen = next_activation_generation();
            let _newer_gen = next_activation_generation();
            let dl_done = InstallJobState {
                state: "done".into(),
                percent: 100,
                step: "Pronto!".into(),
                message: "old-dl ativo".into(),
                job_id: 777,
                instance_id: daemon_instance_id(),
                revision: 0,
                outcome_code: Some("ollama_downloaded".into()),
                model_name: Some("old-dl".into()),
                backend: Some("ollama".into()),
            };
            let published = set_job_done_owned(&dl_job, &tx, 777, Some(stale_gen), dl_done).await;
            assert!(!published, "F-M03: Superseded download completion MUST NOT publish stale success!");
            assert_eq!(dl_job.read().await.outcome_code.as_deref(), Some("activation_superseded"));
            assert_eq!(dl_job.read().await.state, "idle");

            slow_srv.abort();
            fast_srv.abort();
        }

        // 3) F-M06: Typed `/api/tags` probe distinguishes HTTP 401 / 500 / malformed JSON (`Error`)
        //    from `ConfirmedOffline`, AND custom-port server discovery works via `get_setup_status`!
        {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let err_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let err_addr = err_listener.local_addr().unwrap();
            let err_mode = Arc::new(std::sync::atomic::AtomicU8::new(0));
            let err_mode_c = err_mode.clone();
            let err_srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = err_listener.accept().await else { break };
                    let mc = err_mode_c.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        let resp = match mc.load(Ordering::SeqCst) {
                            0 => "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".to_string(),
                            1 => "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n".to_string(),
                            2 => "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 10\r\n\r\n{malformed".to_string(),
                            _ => {
                                let body = r#"{"models":[{"name":"custom-cli-free:7b"}]}"#;
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                    body.len(),
                                    body
                                )
                            }
                        };
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });
            let err_base = format!("http://{err_addr}");
            err_mode.store(0, Ordering::SeqCst);
            assert!(
                matches!(detect_ollama_models_probe(&err_base).await, OllamaTagsProbe::Error(_)),
                "F-M06: HTTP 401 MUST classify as Error, NEVER ConfirmedOffline!"
            );
            err_mode.store(1, Ordering::SeqCst);
            assert!(
                matches!(detect_ollama_models_probe(&err_base).await, OllamaTagsProbe::Error(_)),
                "F-M06: HTTP 500 MUST classify as Error, NEVER ConfirmedOffline!"
            );
            err_mode.store(2, Ordering::SeqCst);
            assert!(
                matches!(detect_ollama_models_probe(&err_base).await, OllamaTagsProbe::Error(_)),
                "F-M06: Malformed JSON MUST classify as Error, NEVER ConfirmedOffline!"
            );
            // Live ready custom-port server discovered directly in `get_setup_status` without CLI gating!
            err_mode.store(3, Ordering::SeqCst);
            let mut st_cfg = EquinoxConfig::default();
            st_cfg.local_engine.set_primary_endpoint_with_backend(
                format!("{err_base}/v1"),
                Some("auto"),
                Some("ollama"),
            );
            let st_eng = LocalEngineManager::new_for_test(&st_cfg.local_engine, Some(16_384), None);
            let st_job = Arc::new(RwLock::new(InstallJobState::default()));
            let setup_st = get_setup_status(&st_cfg, &st_eng, &st_job).await;
            assert_eq!(
                setup_st.ollama_models,
                vec!["custom-cli-free:7b".to_string()],
                "F-M06: get_setup_status MUST discover configured custom-port Ollama inventory!"
            );
            err_srv.abort();

            // Unbound loopback port MUST classify as ConfirmedOffline, while a live hanging TCP
            // listener MUST classify as Error (NEVER ConfirmedOffline)!
            let hang_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let hang_addr = hang_listener.local_addr().unwrap();
            let hang_srv = tokio::spawn(async move {
                let mut held = Vec::new();
                while let Ok((sock, _)) = hang_listener.accept().await {
                    held.push(sock);
                }
            });
            assert!(
                matches!(
                    detect_ollama_models_probe(&format!("http://{hang_addr}")).await,
                    OllamaTagsProbe::Error(_)
                ),
                "F-M06: Live hanging TCP server MUST classify as Error, NEVER ConfirmedOffline!"
            );
            hang_srv.abort();

            let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let closed_port = closed_listener.local_addr().unwrap().port();
            drop(closed_listener);
            assert_eq!(
                detect_ollama_models_probe(&format!("http://127.0.0.1:{closed_port}")).await,
                OllamaTagsProbe::ConfirmedOffline,
                "F-M06: Closed loopback port MUST classify as ConfirmedOffline!"
            );
        }

        // Cycle 10 F-H02 (IPv6 endpoint-less uninstall rejected), F-M03 (delayed download NEVER
        // overwrites newer activation B), & F-M06 (`{"models":[{}]}` rejected + `activate_ollama_quick`
        // honors configured custom Ollama server without requiring IPv4 `:11434`!):
        {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            // 1) F-H02: IPv6 `[::1]:11434/v1` configured without explicit endpoint_hint MUST be rejected!
            let mut v6_only_cfg = EquinoxConfig::default();
            v6_only_cfg.local_engine.set_primary_endpoint_with_backend(
                "http://[::1]:11434/v1".into(),
                Some("auto"),
                Some("ollama"),
            );
            v6_only_cfg.local_engine.model = "shared-v6:7b".into();
            let v6_lock = Arc::new(RwLock::new(v6_only_cfg.clone()));
            let v6_eng = LocalEngineManager::new_for_test(&v6_only_cfg.local_engine, Some(16_384), None);
            let v6_uninst_err = uninstall_model_with_backend(
                "shared-v6:7b",
                Some("ollama"),
                None,
                v6_lock,
                v6_eng,
                db.clone(),
                tx.clone(),
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(
                v6_uninst_err.to_ascii_lowercase().contains("endpoint"),
                "F-H02: Endpoint-less uninstall when configured with IPv6 [::1]:11434/v1 MUST be rejected! got: {v6_uninst_err}"
            );

            // 2) F-M06: `{"models":[{}]}` MUST return Error, NEVER Ready([])!
            let bad_item_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let bad_item_addr = bad_item_listener.local_addr().unwrap();
            let bad_item_srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = bad_item_listener.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        let body = r#"{"models":[{}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    });
                }
            });
            assert!(
                matches!(
                    detect_ollama_models_probe(&format!("http://{bad_item_addr}")).await,
                    OllamaTagsProbe::Error(_)
                ),
                "F-M06: `{{\"models\":[{{}}]}}` MUST classify as Error, NEVER Ready([])!"
            );
            bad_item_srv.abort();

            // 3) F-M03: Delayed Ollama pull A finishes AFTER user activates model B mid-download ->
            //    config MUST preserve model B (NEVER overwritten by A!) AND job MUST mark `activation_superseded`!
            let pull_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let pull_addr = pull_listener.local_addr().unwrap();
            let pulled_a = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let pulled_a_c = pulled_a.clone();
            let pull_srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = pull_listener.accept().await else { break };
                    let pa = pulled_a_c.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        if req.starts_with("GET /api/tags") {
                            let body = if pa.load(Ordering::SeqCst) {
                                r#"{"models":[{"name":"model-b:latest"},{"name":"delayed-a:latest"}]}"#
                            } else {
                                r#"{"models":[{"name":"model-b:latest"}]}"#
                            };
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        } else if req.starts_with("POST /api/pull") {
                            // Delay pull completion long enough for model-b activation to commit mid-download!
                            tokio::time::sleep(Duration::from_millis(220)).await;
                            pa.store(true, Ordering::SeqCst);
                            let body = "{\"status\":\"success\"}\n";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        }
                    });
                }
            });
            let mut dl_cfg = EquinoxConfig::default();
            dl_cfg.local_engine.set_primary_endpoint_with_backend(
                format!("http://{pull_addr}/v1"),
                Some("auto"),
                Some("ollama"),
            );
            let dl_lock = Arc::new(RwLock::new(dl_cfg.clone()));
            let dl_eng = LocalEngineManager::new_for_test(&dl_cfg.local_engine, Some(16_384), None);
            let dl_job = Arc::new(RwLock::new(InstallJobState::default()));
            let pull_ep = format!("http://{pull_addr}/v1");
            // Start pulling `delayed-a:latest`:
            let init_a = install_or_activate_model_with_backend(
                "delayed-a:latest",
                Some("ollama"),
                Some(&pull_ep),
                dl_lock.clone(),
                dl_eng.clone(),
                dl_job.clone(),
                db.clone(),
                tx.clone(),
            )
            .await
            .unwrap();
            assert_eq!(init_a.state, "running");
            // While `delayed-a:latest` is downloading, user activates already-installed `model-b:latest`!
            tokio::time::sleep(Duration::from_millis(40)).await;
            let act_b = install_or_activate_model_with_backend(
                "model-b:latest",
                Some("ollama"),
                Some(&pull_ep),
                dl_lock.clone(),
                dl_eng.clone(),
                dl_job.clone(),
                db.clone(),
                tx.clone(),
            )
            .await
            .unwrap();
            assert_eq!(act_b.outcome_code.as_deref(), Some("ollama_activated"));
            // Wait for background pull of `delayed-a:latest` to settle:
            for _ in 0..40 {
                if dl_job.read().await.state != "running" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            assert_eq!(
                dl_lock.read().await.local_engine.model,
                "model-b:latest",
                "F-M03: Delayed download A MUST NOT overwrite newer activation B in config!"
            );
            assert_eq!(
                dl_job.read().await.outcome_code.as_deref(),
                Some("activation_superseded"),
                "F-M03: Superseded background download MUST settle with activation_superseded!"
            );

            // 4) F-M06: `activate_ollama_quick` uses configured custom server directly (not IPv4 :11434)!
            let quick_res = activate_ollama_quick(&dl_lock, &dl_eng, &db, &tx).await.unwrap();
            assert_eq!(quick_res["endpoint"].as_str(), Some(pull_ep.as_str()));
            assert_eq!(quick_res["ok"].as_bool(), Some(true));

            // 5) Cycle 11 C10-H02: Endpoint-less uninstall when configured with `localhost:11434/v1`
            //    MUST ALSO be rejected (only literal canonical `127.0.0.1:11434` allows implicit IPv4)!
            let mut lh_cfg = EquinoxConfig::default();
            lh_cfg.local_engine.set_primary_endpoint_with_backend(
                "http://localhost:11434/v1".into(),
                Some("auto"),
                Some("ollama"),
            );
            lh_cfg.local_engine.model = "audit-model:7b".into();
            let lh_lock = Arc::new(RwLock::new(lh_cfg.clone()));
            let lh_eng = LocalEngineManager::new_for_test(&lh_cfg.local_engine, Some(16_384), None);
            let lh_uninst_err = uninstall_model_with_backend(
                "audit-model:7b",
                Some("ollama"),
                None,
                lh_lock,
                lh_eng,
                db.clone(),
                tx.clone(),
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(
                lh_uninst_err.to_ascii_lowercase().contains("endpoint"),
                "C10-H02: Endpoint-less uninstall when configured with localhost:11434/v1 MUST be rejected! got: {lh_uninst_err}"
            );

            // 6) Cycle 11 C10-M01: Full `PUT /api/config/local-engine` replacement via
            //    `commit_local_engine_mutation` mid-download MUST supersede the in-flight download!
            pulled_a.store(false, Ordering::SeqCst);
            let mut put_cfg = EquinoxConfig::default();
            put_cfg.local_engine.set_primary_endpoint_with_backend(
                pull_ep.clone(),
                Some("auto"),
                Some("ollama"),
            );
            let put_lock = Arc::new(RwLock::new(put_cfg.clone()));
            let put_eng = LocalEngineManager::new_for_test(&put_cfg.local_engine, Some(16_384), None);
            let put_job = Arc::new(RwLock::new(InstallJobState::default()));
            let init_put_a = install_or_activate_model_with_backend(
                "delayed-a:latest",
                Some("ollama"),
                Some(&pull_ep),
                put_lock.clone(),
                put_eng.clone(),
                put_job.clone(),
                db.clone(),
                tx.clone(),
            )
            .await
            .unwrap();
            assert_eq!(init_put_a.state, "running");
            tokio::time::sleep(Duration::from_millis(40)).await;
            {
                let mut w = put_lock.write().await;
                let (_, put_gen) = commit_local_engine_mutation(&mut w, |c| {
                    c.local_engine.model = "explicit-put-model:latest".into();
                    Ok(c.local_engine.clone())
                })
                .unwrap();
                assert!(put_gen > 0);
            }
            for _ in 0..40 {
                if put_job.read().await.state != "running" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            assert_eq!(
                put_lock.read().await.local_engine.model,
                "explicit-put-model:latest",
                "C10-M01: Full PUT config replacement MUST advance activation generation and block stale download overwrite!"
            );
            assert_eq!(
                put_job.read().await.outcome_code.as_deref(),
                Some("activation_superseded")
            );

            // 7) Cycle 11 C10-M02: `configure_dual_lane_with_status` returns single-probed `(saved, st, act_gen, superseded)`
            //    and detects supersession if a newer activation commits!
            let (_saved_dl, _st_dl, gen_dl, sup_dl) = configure_dual_lane_with_status(
                &put_lock,
                &put_eng,
                &tx,
                DualLaneConfigReq {
                    primary_endpoint: None,
                    primary_model: Some("model-b:latest".into()),
                    coder_model: None,
                    coder_endpoint: None,
                    coder_backend: None,
                    clear_coder_lane: true,
                    allow_remote_endpoint: false,
                },
            )
            .await
            .unwrap();
            assert!(gen_dl > 0);
            assert!(!sup_dl);

            // 8) Cycle 12 C11-H02: Endpoint-less uninstall when configured with remote HTTPS Ollama
            //    (`https://ollama.example:11434/v1`) MUST BE REJECTED (NEVER falling back to 127.0.0.1:11434)!
            {
                let mut ext_ol_cfg = EquinoxConfig::default();
                ext_ol_cfg.local_engine.mode = "external".into();
                ext_ol_cfg.local_engine.endpoint = "https://ollama.example:11434/v1".into();
                ext_ol_cfg.local_engine.primary_backend = Some("ollama".into());
                ext_ol_cfg.local_engine.model = "shared:latest".into();
                let ext_lock = Arc::new(RwLock::new(ext_ol_cfg.clone()));
                let ext_eng = LocalEngineManager::new_for_test(&ext_ol_cfg.local_engine, Some(16_384), None);
                let ext_err = uninstall_model_with_backend(
                    "shared:latest",
                    Some("ollama"),
                    None,
                    ext_lock,
                    ext_eng,
                    db.clone(),
                    tx.clone(),
                )
                .await
                .unwrap_err()
                .to_string();
                assert!(
                    ext_err.contains("ollama.example") && ext_err.to_ascii_lowercase().contains("endpoint"),
                    "C11-H02: Endpoint-less uninstall with external HTTPS Ollama MUST reject implicit IPv4 fallback! got: {ext_err}"
                );
            }

            // 9) Cycle 12 C11-M01:
            //    (a) Delayed `/api/tags` preflight on activation A while PUT B commits -> A MUST NOT overwrite B!
            //    (b) Independent CLI write bumping persisted on-disk `config_revision` blocks stale activation!
            {
                let tags_gate = Arc::new(tokio::sync::Notify::new());
                let tags_arrived = Arc::new(tokio::sync::Notify::new());
                let tg = tags_gate.clone();
                let ta = tags_arrived.clone();
                let slow_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let slow_addr = slow_listener.local_addr().unwrap();
                let slow_ep = format!("http://{slow_addr}/v1");
                let slow_srv = tokio::spawn(async move {
                    loop {
                        let Ok((mut sock, _)) = slow_listener.accept().await else { break };
                        let tg = tg.clone();
                        let ta = ta.clone();
                        tokio::spawn(async move {
                            let mut buf = [0u8; 4096];
                            let n = sock.read(&mut buf).await.unwrap_or(0);
                            let req = String::from_utf8_lossy(&buf[..n]).to_string();
                            if req.starts_with("GET /api/tags") {
                                ta.notify_one();
                                tg.notified().await;
                                let body = r#"{"models":[{"name":"stale-a:7b"}]}"#;
                                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body);
                                let _ = sock.write_all(resp.as_bytes()).await;
                            } else {
                                let body = r#"{"data":[{"id":"stale-a:7b"}]}"#;
                                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body);
                                let _ = sock.write_all(resp.as_bytes()).await;
                            }
                        });
                    }
                });

                let mut pre_cfg = EquinoxConfig::default();
                pre_cfg.local_engine.set_primary_endpoint_with_backend(slow_ep.clone(), Some("auto"), Some("ollama"));
                let pre_lock = Arc::new(RwLock::new(pre_cfg.clone()));
                let pre_eng = LocalEngineManager::new_for_test(&pre_cfg.local_engine, Some(16_384), None);
                let pre_job = Arc::new(RwLock::new(InstallJobState::default()));

                let a_lock = pre_lock.clone();
                let a_eng = pre_eng.clone();
                let a_job = pre_job.clone();
                let a_db = db.clone();
                let a_tx = tx.clone();
                let a_ep = slow_ep.clone();
                let handle_a = tokio::spawn(async move {
                    install_or_activate_model_with_backend(
                        "stale-a:7b",
                        Some("ollama"),
                        Some(&a_ep),
                        a_lock,
                        a_eng,
                        a_job,
                        a_db,
                        a_tx,
                    )
                    .await
                });
                // Wait until A is paused inside async `/api/tags` preflight!
                tags_arrived.notified().await;
                // Now PUT B commits a newer operator config!
                {
                    let mut w = pre_lock.write().await;
                    commit_local_engine_mutation(&mut w, |c| {
                        c.local_engine.model = "operator-put-b:latest".into();
                        Ok(())
                    })
                    .unwrap();
                }
                // Release A's delayed `/api/tags` response!
                tags_gate.notify_waiters();
                let res_a = handle_a.await.unwrap().unwrap();
                assert_eq!(
                    res_a.outcome_code.as_deref(),
                    Some("activation_superseded"),
                    "C11-M01: Delayed preflight activation A MUST be superseded by concurrent PUT B!"
                );
                assert_eq!(
                    pre_lock.read().await.local_engine.model,
                    "operator-put-b:latest",
                    "C11-M01: Operator PUT B MUST survive A's delayed /api/tags preflight!"
                );
                slow_srv.abort();

                // (b) Cross-process disk `config_revision` test via explicit temp config file:
                let cfg_path = dir.join("cli_race_config.toml");
                let mut daemon_cfg = EquinoxConfig::default();
                daemon_cfg.local_engine.model = "initial-model".into();
                daemon_cfg.save_to(&cfg_path).unwrap();
                let snap_gen = current_activation_generation();
                let snap_rev = daemon_cfg.local_engine.config_revision;
                // Independent CLI process edits the SAME config file and bumps config_revision on disk!
                let mut cli_cfg = EquinoxConfig::load_from(&cfg_path).unwrap();
                EquinoxConfig::mutate_locked_at(&mut cli_cfg, &cfg_path, |c| {
                    c.local_engine.model = "cli-chosen-model".into();
                    c.local_engine.config_revision = c.local_engine.config_revision.saturating_add(1);
                    Ok(())
                })
                .unwrap();
                // Daemon's in-process ACTIVATION_GENERATION did NOT change, yet disk revision DID!
                let daemon_attempt = commit_local_engine_mutation_if_unmodified_at(
                    &mut daemon_cfg,
                    &cfg_path,
                    snap_gen,
                    snap_rev,
                    |c| {
                        c.local_engine.model = "stale-daemon-activation".into();
                        Ok(())
                    },
                )
                .unwrap();
                assert!(
                    daemon_attempt.is_none(),
                    "C11-M01: On-disk config_revision bump from independent CLI MUST block stale daemon commit!"
                );
                let persisted = EquinoxConfig::load_from(&cfg_path).unwrap();
                assert_eq!(persisted.local_engine.model, "cli-chosen-model");
                assert_eq!(daemon_cfg.local_engine.model, "cli-chosen-model");
            }

            // 10) Cycle 12 C11-M02: True concurrent dual-lane supersession + single-probe count!
            {
                let gate_a = Arc::new(tokio::sync::Notify::new());
                let seen_first = Arc::new(tokio::sync::Notify::new());
                let req_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let ga = gate_a.clone();
                let sf = seen_first.clone();
                let ri = req_idx.clone();
                let dl_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let dl_addr = dl_listener.local_addr().unwrap();
                let dl_ep = format!("http://{dl_addr}/v1");
                let dl_srv = tokio::spawn(async move {
                    loop {
                        let Ok((mut sock, _)) = dl_listener.accept().await else { break };
                        let ga = ga.clone();
                        let sf = sf.clone();
                        let ri = ri.clone();
                        tokio::spawn(async move {
                            let mut buf = [0u8; 4096];
                            let _ = sock.read(&mut buf).await;
                            let idx = ri.fetch_add(1, Ordering::SeqCst);
                            if idx == 0 {
                                sf.notify_one();
                                ga.notified().await;
                            }
                            let body = r#"{"data":[{"id":"dl-a"},{"id":"dl-b"}]}"#;
                            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body);
                            let _ = sock.write_all(resp.as_bytes()).await;
                        });
                    }
                });

                let mut dl_cfg = EquinoxConfig::default();
                dl_cfg.local_engine.mode = "external".into();
                dl_cfg.local_engine.endpoint = dl_ep.clone();
                dl_cfg.local_engine.model = "dl-a".into();
                let dl_lock = Arc::new(RwLock::new(dl_cfg.clone()));
                let dl_eng = LocalEngineManager::new_for_test(&dl_cfg.local_engine, Some(16_384), None);

                let l1 = dl_lock.clone();
                let e1 = dl_eng.clone();
                let t1 = tx.clone();
                let h1 = tokio::spawn(async move {
                    configure_dual_lane_with_status(
                        &l1,
                        &e1,
                        &t1,
                        DualLaneConfigReq {
                            primary_endpoint: None,
                            primary_model: Some("dl-a".into()),
                            coder_model: None,
                            coder_endpoint: None,
                            coder_backend: None,
                            clear_coder_lane: true,
                            allow_remote_endpoint: false,
                        },
                    )
                    .await
                });
                // Wait until Request A is paused inside its single `engine.status()` probe!
                seen_first.notified().await;
                // Request B runs to completion and advances `ACTIVATION_GENERATION`!
                let (_sb, _stb, gen_b, sup_b) = configure_dual_lane_with_status(
                    &dl_lock,
                    &dl_eng,
                    &tx,
                    DualLaneConfigReq {
                        primary_endpoint: None,
                        primary_model: Some("dl-b".into()),
                        coder_model: None,
                        coder_endpoint: None,
                        coder_backend: None,
                        clear_coder_lane: true,
                        allow_remote_endpoint: false,
                    },
                )
                .await
                .unwrap();
                assert!(!sup_b, "C11-M02: Newer Request B MUST NOT be superseded!");
                // Release Request A's stalled status probe!
                gate_a.notify_waiters();
                let (_sa, _sta, gen_a, sup_a) = h1.await.unwrap().unwrap();
                assert!(gen_a < gen_b);
                assert!(
                    sup_a,
                    "C11-M02: Stale Request A whose probe finished after Request B MUST return superseded=true!"
                );
                assert_eq!(
                    dl_eng.outbound_request_count(),
                    2,
                    "C11-M02: Two dual-lane requests MUST execute exactly 1 probe each (total 2, not 4)!"
                );
                dl_srv.abort();
            }

            // 11) Cycle 12 C11-M04: `get_setup_status` on primary + coder sharing authenticated
            //     Magnitude endpoint MUST report `magnitude_online=true` AND non-empty `magnitude_models`!
            {
                let mag_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let mag_addr = mag_listener.local_addr().unwrap();
                let mag_srv = tokio::spawn(async move {
                    loop {
                        let Ok((mut sock, _)) = mag_listener.accept().await else { break };
                        tokio::spawn(async move {
                            let mut buf = [0u8; 4096];
                            let n = sock.read(&mut buf).await.unwrap_or(0);
                            let req_lower = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                            let resp = if req_lower.contains("authorization: bearer setup-shared-tok") {
                                let body = r#"{"data":[{"id":"qwen3-coder-30b-a3b"},{"id":"mag-2"}]}"#;
                                format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                            } else {
                                "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".to_string()
                            };
                            let _ = sock.write_all(resp.as_bytes()).await;
                        });
                    }
                });
                let shared_mag_ep = format!("http://{mag_addr}/inference/v1");
                let mut m_cfg = EquinoxConfig::default();
                m_cfg.local_engine.mode = "external".into();
                m_cfg.local_engine.endpoint = shared_mag_ep.clone();
                m_cfg.local_engine.model = "qwen3-coder-30b-a3b".into();
                m_cfg.local_engine.api_key = Some("setup-shared-tok".into());
                m_cfg.local_engine.coder_endpoint = Some(shared_mag_ep.clone());
                m_cfg.local_engine.coder_backend = Some("magnitude".into());
                m_cfg.local_engine.coder_model = Some("qwen3-coder-30b-a3b".into());
                m_cfg.local_engine.coder_api_key = None; // inherits primary api_key
                let m_eng = LocalEngineManager::new_for_test(&m_cfg.local_engine, Some(16_384), None);
                let m_job = Arc::new(RwLock::new(InstallJobState::default()));
                let st = get_setup_status(&m_cfg, &m_eng, &m_job).await;
                assert!(st.magnitude_online, "C11-M04: Shared authenticated Magnitude MUST report magnitude_online=true!");
                assert_eq!(
                    st.magnitude_models.len(),
                    2,
                    "C11-M04: Shared authenticated Magnitude MUST preserve `/models` inventory in get_setup_status!"
                );
                mag_srv.abort();
            }

            // 12) Cycle 13 C12-M03: `probe_magnitude_for_onboarding` MUST match strictly by the
            //     coder lane's credential fingerprint — when primary succeeds (200) and coder key
            //     returns 401 on the SAME Magnitude URL, onboarding MUST return `None`!
            {
                let auth_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let auth_addr = auth_listener.local_addr().unwrap();
                let auth_srv = tokio::spawn(async move {
                    loop {
                        let Ok((mut sock, _)) = auth_listener.accept().await else { break };
                        tokio::spawn(async move {
                            let mut buf = [0u8; 4096];
                            let n = sock.read(&mut buf).await.unwrap_or(0);
                            let req_lower = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                            let resp = if req_lower.contains("authorization: bearer primary-good") {
                                let body = r#"{"data":[{"id":"qwen3-coder-30b-a3b"}]}"#;
                                format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body)
                            } else {
                                "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".to_string()
                            };
                            let _ = sock.write_all(resp.as_bytes()).await;
                        });
                    }
                });
                let shared_ep = format!("http://{auth_addr}/inference/v1");
                let mut split_cfg = EquinoxConfig::default().local_engine;
                split_cfg.mode = "external".into();
                split_cfg.endpoint = shared_ep.clone();
                split_cfg.api_key = Some("primary-good".into());
                split_cfg.coder_endpoint = Some(shared_ep.clone());
                split_cfg.coder_backend = Some("magnitude".into());
                split_cfg.coder_api_key = Some("coder-unauthorized".into());
                let probed = probe_magnitude_for_onboarding(&split_cfg, &shared_ep).await;
                assert!(
                    probed.is_none(),
                    "C12-M03: Unauthorized coder credential MUST NOT inherit primary 200 inventory during onboarding!"
                );
                auth_srv.abort();
            }

            // 13) Cycle 13 C12-L01 + C12-L02 + C12-M01 + C12-M13:
            //     (a) Returned `LocalEngineConfig.config_revision` matches post-increment disk revision!
            //     (b) Pre-trim control rejection on `configure_dual_lane_with_status` (`\t`, NEL `\u{0085}`)!
            //     (c) Managed Qwen4 endpoint hint accepts omitted / canonical `:8080/v1` and rejects custom/controls!
            //     (d) Stale onboarding/uninstall fallback aborts when concurrent writer bumped revision!
            {
                let rev_dir = std::env::temp_dir().join(format!("equinox_c13_rev_{}", uuid::Uuid::new_v4()));
                std::fs::create_dir_all(&rev_dir).unwrap();
                let rev_path = rev_dir.join("config.toml");
                let mut rev_cfg = EquinoxConfig::default();
                rev_cfg.local_engine.config_revision = 8;
                rev_cfg.save_to(&rev_path).unwrap();
                let g0 = current_activation_generation();
                let (cloned_after, _g1) = commit_local_engine_mutation_if_unmodified_at(
                    &mut rev_cfg,
                    &rev_path,
                    g0,
                    8,
                    |c| {
                        c.local_engine.model = "rev-checked:7b".into();
                        Ok(c.local_engine.clone())
                    },
                )
                .unwrap()
                .expect("C12-L02: expected revision 8 commit to succeed");
                assert_eq!(
                    cloned_after.config_revision, 9,
                    "C12-L02: Returned config MUST carry the committed post-increment revision 9 (not stale 8)!"
                );
                let reloaded = EquinoxConfig::load_from(&rev_path).unwrap();
                assert_eq!(reloaded.local_engine.config_revision, 9);

                let ctl_lock = Arc::new(RwLock::new(EquinoxConfig::default()));
                let ctl_eng = LocalEngineManager::new_for_test(&EquinoxConfig::default().local_engine, Some(16_384), None);
                for bad_ep in [
                    "http://127.0.0.1:10100/inference/v1\t",
                    "http://127.0.0.1:10100/inference/v1\u{0085}",
                ] {
                    let err = configure_dual_lane_with_status(
                        &ctl_lock,
                        &ctl_eng,
                        &tx,
                        DualLaneConfigReq {
                            primary_endpoint: None,
                            primary_model: None,
                            coder_model: Some("qwen3-coder-30b-a3b".into()),
                            coder_endpoint: Some(bad_ep.to_string()),
                            coder_backend: Some("magnitude".into()),
                            clear_coder_lane: false,
                            allow_remote_endpoint: false,
                        },
                    )
                    .await
                    .expect_err("C12-L01: Boundary control chars MUST be rejected before trimming!");
                    assert!(
                        err.to_string().contains("controle") || err.to_string().contains("inválid"),
                        "Unexpected error for bad_ep {bad_ep:?}: {err}"
                    );
                }

                assert!(validate_managed_qwen4_endpoint_hint(None, "Instalação").is_ok());
                assert!(validate_managed_qwen4_endpoint_hint(Some("http://127.0.0.1:8080/v1"), "Instalação").is_ok());
                assert!(validate_managed_qwen4_endpoint_hint(Some("http://127.0.0.1:8080/v1"), "Remoção").is_ok());
                assert!(validate_managed_qwen4_endpoint_hint(Some("http://127.0.0.1:18080/v1"), "Remoção").is_err());
                assert!(validate_managed_qwen4_endpoint_hint(Some("http://127.0.0.1:8080/v1\t"), "Instalação").is_err());

                let mut concurrent = EquinoxConfig::load_from(&rev_path).unwrap();
                concurrent.local_engine.model.clear();
                concurrent.local_engine.config_revision = 10;
                concurrent.save_to(&rev_path).unwrap();
                let g_cur = current_activation_generation();
                let stale_commit = commit_local_engine_mutation_if_unmodified_at(
                    &mut rev_cfg,
                    &rev_path,
                    g_cur,
                    9,
                    |c| {
                        c.local_engine.model = "stale-fallback:7b".into();
                        Ok(())
                    },
                )
                .unwrap();
                assert!(
                    stale_commit.is_none(),
                    "C12-M01: Stale onboarding/fallback commit MUST NOT overwrite newer revision 10!"
                );
                let final_disk = EquinoxConfig::load_from(&rev_path).unwrap();
                assert!(
                    final_disk.local_engine.model.is_empty() && final_disk.local_engine.config_revision == 10,
                    "C12-M01: Concurrent writer's intentionally empty model at rev 10 MUST be preserved!"
                );
                let _ = std::fs::remove_dir_all(&rev_dir);
            }

            // 14) Cycle 14 C13-H01 + Cycle 15 C14-H01: Explicit `rnj-1:latest` uninstall MUST reject inventory that
            //     rotated to `rnj-1:custom`, AND bare `rnj-1` MUST also refuse deleting non-`:latest` `rnj-1:custom`!
            assert!(
                resolve_exact_ollama_uninstall_tag(&["rnj-1:custom".into()], "rnj-1:latest", "rnj-1").is_err(),
                "C13-H01: Explicit tag `rnj-1:latest` MUST NOT match rotated `rnj-1:custom`!"
            );
            assert!(
                resolve_exact_ollama_uninstall_tag(&["rnj-1:custom".into()], "rnj-1", "rnj-1").is_err(),
                "C14-H01: Bare ID `rnj-1` MUST NOT silently delete non-`:latest` `rnj-1:custom`!"
            );
            assert_eq!(
                resolve_exact_ollama_uninstall_tag(&["rnj-1:latest".into()], "rnj-1:latest", "rnj-1").unwrap(),
                "rnj-1:latest"
            );

            // 15) Cycle 16 C15-M06: Non-catalog HF Radar bare ref MUST fail closed on ambiguity & match exact tag!
            let hf_inv = vec![
                "hf.co/org/Model-GGUF:a".to_string(),
                "hf.co/org/Model-GGUF:b".to_string(),
            ];
            assert!(
                resolve_installed_ollama_tag_for_activation(&hf_inv, "hf.co/org/Model-GGUF").is_err(),
                "C15-M06: Ambiguous non-catalog HF Radar reference MUST be rejected!"
            );
            assert_eq!(
                resolve_installed_ollama_tag_for_activation(&hf_inv, "hf.co/org/Model-GGUF:b")
                    .unwrap()
                    .as_deref(),
                Some("hf.co/org/Model-GGUF:b")
            );

            pull_srv.abort();
        }

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn c18_m03_bump_setup_revision_advances_and_evicts_cache() {
        let before = current_setup_revision();
        crate::warm_cache::put("setup:status:v2", json!({ "status": { "ok": true } }), 25);
        assert!(crate::warm_cache::get("setup:status:v2").is_some());
        let after = bump_setup_revision();
        assert!(after > before, "C18-M03: setup revision MUST advance monotonically!");
        assert!(
            current_setup_revision() >= after,
            "C18-M03: setup revision MUST remain >= committed `after` under concurrent tests!"
        );
        assert!(
            crate::warm_cache::get("setup:status:v2").is_none(),
            "C18-M03: setup:status:v2 cache MUST be evicted on setup revision bump!"
        );
    }

    #[test]
    fn c19_m02_setup_revision_advances_before_fallible_followup() {
        let before = current_setup_revision();
        crate::warm_cache::put("setup:status:v2", json!({ "status": { "ok": true } }), 25);
        // Simulate committed config mutation followed by an Err path in downstream sync.
        let res: Result<()> = (|| {
            bump_setup_revision();
            Err(anyhow!("simulated filesystem write error"))
        })();
        assert!(res.is_err());
        assert!(current_setup_revision() > before);
        assert!(crate::warm_cache::get("setup:status:v2").is_none());
    }

    #[test]
    fn magnitude_bundle_manifest_selector_validates_integrity() {
        let manifest = json!({
            "artifacts": [
                {
                    "id": "cli-only-windows-x64-msvc",
                    "filename": "magnitude-cli-only-windows-x64-msvc.tar.gz",
                    "bytes": 96408563,
                    "sha256": "0a9dd18121b182fabd7bda1fe585ec095a9febef82fcdae52956e874e6852436"
                },
                {
                    "id": "cli-only-darwin-arm64",
                    "filename": "magnitude-cli-only-darwin-arm64.tar.gz",
                    "bytes": 67790446,
                    "sha256": "8b24a1f70f6dfa150671eb04e722e4b67235aa7f3d0e6eb5254b9cd5d047fe56"
                }
            ]
        });
        let (id, fname, bytes, sha) = select_magnitude_cli_artifact(&manifest, "windows", "x86_64").unwrap();
        assert_eq!(id, "cli-only-windows-x64-msvc");
        assert_eq!(fname, "magnitude-cli-only-windows-x64-msvc.tar.gz");
        assert_eq!(bytes, 96408563);
        assert_eq!(sha.len(), 64);

        // Reject path traversal filename
        let bad_name = json!({"artifacts": [{"id": "cli-only-windows-x64-msvc", "filename": "../evil.tar.gz", "bytes": 100, "sha256": "0a9dd18121b182fabd7bda1fe585ec095a9febef82fcdae52956e874e6852436"}]});
        assert!(select_magnitude_cli_artifact(&bad_name, "windows", "x86_64").is_err());

        // Reject short SHA-256
        let bad_sha = json!({"artifacts": [{"id": "cli-only-windows-x64-msvc", "filename": "a.tar.gz", "bytes": 100, "sha256": "deadbeef"}]});
        assert!(select_magnitude_cli_artifact(&bad_sha, "windows", "x86_64").is_err());

        // Reject oversized bundle
        let bad_size = json!({"artifacts": [{"id": "cli-only-windows-x64-msvc", "filename": "a.tar.gz", "bytes": 9999999999u64, "sha256": "0a9dd18121b182fabd7bda1fe585ec095a9febef82fcdae52956e874e6852436"}]});
        assert!(select_magnitude_cli_artifact(&bad_size, "windows", "x86_64").is_err());
    }

    #[test]
    fn onboard_helpers_pick_supported_magnitude_models_and_detect_factory_defaults() {
        let mut cfg = EquinoxConfig::default();
        assert!(is_factory_default_local_engine(&cfg.local_engine));
        cfg.local_engine.coder_backend = Some("magnitude".into());
        assert!(!is_factory_default_local_engine(&cfg.local_engine));

        let mut custom = EquinoxConfig::default();
        custom.local_engine.endpoint = "http://127.0.0.1:11434/v1".into();
        custom.local_engine.model = "qwen3.5:9b".into();
        assert!(!is_factory_default_local_engine(&custom.local_engine));

        let hw_big = config::HardwareProfile {
            os: "windows".into(),
            arch: "x86_64".into(),
            cpu_brand: "Test CPU".into(),
            cpu_cores: 16,
            ram_total_mb: 32_000,
            ram_available_mb: 24_000,
            equinox_rss_mb: 40.0,
            gpu: Some(config::GpuInfo {
                name: "RTX 4080 SUPER".into(),
                vram_total_mb: 16_000,
                vram_used_mb: 1_000,
                vram_free_mb: 15_000,
                utilization_pct: 5,
            }),
            recommended_quant: "IQ2_S".into(),
            recommended_note: String::new(),
        };
        let big = fallback_supported_magnitude_model(&hw_big);
        assert!(!big.contains("qwen3-coder-30b-a3b"));
        assert!(!big.contains("qwen3-next-80b-a3b"));
        assert!(big.contains("Qwen4-35B-A3B"));

        let hw_small = config::HardwareProfile {
            os: "windows".into(),
            arch: "x86_64".into(),
            cpu_brand: "Laptop CPU".into(),
            cpu_cores: 8,
            ram_total_mb: 16_000,
            ram_available_mb: 8_000,
            equinox_rss_mb: 40.0,
            gpu: None,
            recommended_quant: "Q4_K_M".into(),
            recommended_note: String::new(),
        };
        assert_eq!(fallback_supported_magnitude_model(&hw_small), "qwen3.5:9b");
    }
}
