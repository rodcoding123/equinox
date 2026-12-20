use crate::brain;
use crate::config::EquinoxConfig;
use crate::db::{Db, NewMemory, WorkOrder, WorkOrderFailureCategory};
use crate::llm::LocalEngineManager;
use crate::notify;
use crate::providers;
use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, Notify, broadcast};
use uuid::Uuid;
use walkdir::WalkDir;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueStatus {
    pub max_concurrent: usize,
    pub min_free_ram_mb: u64,
    pub running_count: usize,
    pub queued_count: usize,
    pub running_ids: Vec<String>,
    pub queued_ids: Vec<String>,
    pub ram_free_mb: u64,
    pub ram_total_mb: u64,
    pub vram_free_mb: Option<u64>,
    pub vram_total_mb: Option<u64>,
    pub engine_loaded: bool,
    /// "smooth" | "busy" | "tight" | "protected"
    pub pressure: String,
    pub summary_pt: String,
}

struct QueueInner {
    running_ids: Vec<String>,
    queued_ids: VecDeque<String>,
}

struct LocalQueueState {
    inner: StdMutex<QueueInner>,
    notify: Notify,
}

fn queue_state() -> &'static Arc<LocalQueueState> {
    static STATE: OnceLock<Arc<LocalQueueState>> = OnceLock::new();
    STATE.get_or_init(|| {
        Arc::new(LocalQueueState {
            inner: StdMutex::new(QueueInner {
                running_ids: Vec::new(),
                queued_ids: VecDeque::new(),
            }),
            notify: Notify::new(),
        })
    })
}

fn verify_gate() -> &'static AsyncMutex<()> {
    static LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| AsyncMutex::new(()))
}

pub fn notify_queue_changed() {
    queue_state().notify.notify_waiters();
}

pub fn queue_is_empty() -> bool {
    queue_state()
        .inner
        .lock()
        .map(|g| g.running_ids.is_empty() && g.queued_ids.is_empty())
        .unwrap_or(true)
}

pub fn queue_position(wo_id: &str) -> Option<usize> {
    let g = queue_state().inner.lock().ok()?;
    g.queued_ids
        .iter()
        .position(|id| id == wo_id)
        .map(|idx| idx + 1)
}

pub fn is_tracked_in_queue(wo_id: &str) -> bool {
    queue_state()
        .inner
        .lock()
        .map(|g| {
            g.running_ids.iter().any(|id| id == wo_id)
                || g.queued_ids.iter().any(|id| id == wo_id)
        })
        .unwrap_or(false)
}

/// M18-01: Centralized terminal failure setter so every originating failure site assigns an
/// explicit `WorkOrderFailureCategory` instead of falling through to ambiguous defaults.
fn mark_work_order_failed(
    wo: &mut WorkOrder,
    category: WorkOrderFailureCategory,
    error: impl Into<String>,
) {
    wo.status = "failed".to_string();
    wo.failure_category = Some(category);
    wo.error = Some(error.into());
}

/// M22-01: Authoritative outcome formatter shared across handoffs, transit events, desktop
/// notifications, and MCP reports. On `failed` orders, ALWAYS prioritizes `wo.error` ahead of any
/// earlier pre-failure `wo.summary` (retaining prior summary strictly as secondary context).
pub fn authoritative_work_order_outcome(wo: &WorkOrder) -> String {
    let err = wo.error.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let sum = wo.summary.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if wo.status == "failed" {
        match (err, sum) {
            (Some(e), Some(s)) if e != s => {
                format!("FAILED: {e} (prior summary: {})", truncate(s, 400))
            }
            (Some(e), _) => format!("FAILED: {e}"),
            (None, Some(s)) => format!("FAILED: {s}"),
            (None, None) => "FAILED".to_string(),
        }
    } else {
        sum.or(err).unwrap_or("completed").to_string()
    }
}

static DAEMON_OWNS_QUEUE: AtomicBool = AtomicBool::new(false);

/// Marks this process as the authoritative `equinox serve` queue owner so `fail_if_stale_orphan`
/// distinguishes a genuinely dead daemon job from a job actively running in a sibling daemon process.
pub fn mark_daemon_owns_queue() {
    DAEMON_OWNS_QUEUE.store(true, AtomicOrdering::SeqCst);
}

pub fn daemon_owns_queue() -> bool {
    DAEMON_OWNS_QUEUE.load(AtomicOrdering::SeqCst)
}

/// M22-01: Single eligibility predicate matching `apply_worktree_to_repo` so MCP reports never
/// advise applying failed or unverified worktrees.
pub fn is_worktree_apply_eligible(wo: &WorkOrder) -> bool {
    wo.worktree_path.is_some()
        && wo.status == "succeeded"
        && wo.verify_passed == Some(true)
        && wo
            .verified_patch_sha256
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
}

/// Hard local SLA safety reaper: NEVER kills an actively running Magnitude job below its 420s SLA
/// (or a standard local job below 240s), and never mistakes a live `equinox serve` job for an orphan
/// when polled from an `equinox mcp` stdio bridge process.
pub fn fail_if_stale_orphan(db: &Db, wo: &mut WorkOrder) -> bool {
    if (wo.status != "queued" && wo.status != "running") || wo.assigned_engine != "local" {
        return false;
    }
    let ref_ts = wo.started_at.as_deref().unwrap_or(&wo.created_at);
    let age_secs = chrono::DateTime::parse_from_rfc3339(ref_ts)
        .map(|dt| (Utc::now() - dt.with_timezone(&Utc)).num_seconds())
        .unwrap_or(0);
    let tracked = is_tracked_in_queue(&wo.id);
    let model_trimmed = wo.local_model.trim();
    let is_magnitude_wo = model_trimmed.starts_with("hf:")
        || model_trimmed.starts_with("local:")
        || wo.local_model_label.is_some();
    let max_tracked_secs = if is_magnitude_wo { 480 } else { 240 };
    let daemon_orphan_secs = if is_magnitude_wo { 180 } else { 120 };
    let is_orphan = !tracked && daemon_owns_queue() && age_secs >= daemon_orphan_secs;
    let exceeded_hard_cap = age_secs >= max_tracked_secs;
    if is_orphan || exceeded_hard_cap {
        let msg = if is_orphan {
            "Worker local órfão/interrompido (não está mais na fila ativa) — não espere; conclua esta fatia direto no frontier.".to_string()
        } else {
            format!(
                "SLA local excedido ({age_secs}s > {max_tracked_secs}s) — interrompido para não travar a sessão; conclua direto no frontier sem reenviar."
            )
        };
        mark_work_order_failed(wo, WorkOrderFailureCategory::Infrastructure, msg);
        wo.finished_at = Some(Utc::now().to_rfc3339());
        let _ = db.update_work_order(wo);
        return true;
    }
    false
}

struct QueueSlotGuard {
    wo_id: String,
    tx: broadcast::Sender<String>,
}

impl Drop for QueueSlotGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = queue_state().inner.lock() {
            g.running_ids.retain(|id| id != &self.wo_id);
            g.queued_ids.retain(|id| id != &self.wo_id);
        }
        queue_state().notify.notify_waiters();
        emit(&self.tx, "queue_updated", json!({"released": self.wo_id}));
    }
}

/// H-03 + C2-H05: Pure cold-load RAM admission check for the resolved coder/candidate lane.
/// Exempts admission ONLY when `coder_model_resident == true` (exact model on exact backend verified loaded).
pub fn evaluate_cold_load_ram_admission(
    cfg: &EquinoxConfig,
    coder_model_resident: bool,
    ram_available_mb: u64,
    vram_total_mb: Option<u64>,
) -> std::result::Result<(), (u64, u64)> {
    if coder_model_resident {
        return Ok(());
    }
    let min_ram = cfg.effective_min_free_ram_mb(vram_total_mb);
    let spill_mb = cfg.estimated_ram_spill_mb(vram_total_mb);
    if ram_available_mb >= min_ram {
        Ok(())
    } else {
        Err((min_ram, spill_mb))
    }
}

/// C2-H05: Shared spill-aware cold-load RAM admission guard reused by BOTH worker queue admission
/// and AutoResearch shootout candidates!
pub async fn check_candidate_cold_load_admission(
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
) -> std::result::Result<(), String> {
    let coder_cfg = cfg.local_engine.for_coder_role();
    let resident = engine.is_model_resident(&coder_cfg).await;
    let fresh_ram = crate::config::fresh_ram_available_mb();
    let vram_total = crate::config::detect_hardware().gpu.map(|g| g.vram_total_mb);
    match evaluate_cold_load_ram_admission(cfg, resident, fresh_ram, vram_total) {
        Ok(()) => Ok(()),
        Err((min_ram, spill_mb)) => Err(format!(
            "RAM livre ({:.1} GB) abaixo do mínimo seguro ({:.1} GB · spill ~{:.1} GB) para carregar `{}`",
            fresh_ram as f64 / 1024.0,
            min_ram as f64 / 1024.0,
            spill_mb as f64 / 1024.0,
            coder_cfg.model
        )),
    }
}

/// M-08 + C2-M06: Finalizes `wo.verify_passed` ensuring a failed optional verification followed by
/// an unverified edit NEVER disappears into `None` (unverified success)!
fn resolve_final_verify_passed(
    last_verify_passed: Option<bool>,
    last_optional_verify_passed: Option<bool>,
    had_optional_verify_failure: bool,
) -> Option<bool> {
    last_verify_passed.or_else(|| {
        if last_optional_verify_passed == Some(false) || had_optional_verify_failure {
            Some(false)
        } else {
            None
        }
    })
}

/// M-08: Evaluates whether verification is currently failing for the LATEST edit generation,
/// tracking official and optional verifications independently so optional verify failures on
/// `verify_cmd = None` jobs still trigger Self-Repair Gate while post-verify edits invalidate stale failures!
fn verify_failure_is_fresh(
    edit_gen: u64,
    official_verify_gen: Option<u64>,
    last_verify_passed: Option<bool>,
    optional_verify_gen: Option<u64>,
    last_optional_verify_passed: Option<bool>,
) -> bool {
    let official_fail = official_verify_gen == Some(edit_gen) && last_verify_passed == Some(false);
    let optional_fail = optional_verify_gen == Some(edit_gen) && last_optional_verify_passed == Some(false);
    official_fail || optional_fail
}

pub async fn queue_status(cfg: &EquinoxConfig, engine: &LocalEngineManager) -> QueueStatus {
    let hw = crate::config::detect_hardware();
    // H-03: Resolve the CODER lane FIRST and verify exact model residency (NOT primary daemon reachability)!
    let coder_cfg = cfg.local_engine.for_coder_role();
    let engine_loaded = engine.is_model_resident(&coder_cfg).await;
    let (running_ids, queued_ids) = queue_state()
        .inner
        .lock()
        .map(|g| (g.running_ids.clone(), g.queued_ids.iter().cloned().collect::<Vec<_>>()))
        .unwrap_or_default();
    let running_count = running_ids.len();
    let queued_count = queued_ids.len();
    let max_concurrent = cfg.routing.max_concurrent_local_jobs.clamp(1, 3);
    let vram_total = hw.gpu.as_ref().map(|g| g.vram_total_mb);
    let ram_spill_mb = cfg.estimated_ram_spill_mb(vram_total);
    let min_free = cfg.effective_min_free_ram_mb(vram_total);

    let (pressure, summary_pt) = if evaluate_cold_load_ram_admission(cfg, engine_loaded, hw.ram_available_mb, vram_total).is_err() {
        let tip = if ram_spill_mb > 0 {
            " (modelo híbrido GPU+RAM — troque para um modelo 100% VRAM como Qwen 3.5 9B ou GPT-OSS 20B em Minhas IAs para usar 0 GB de RAM)"
        } else {
            ""
        };
        (
            "protected".to_string(),
            format!(
                "Proteção anti-travamento ativa ({:.1} GB RAM livre < {:.1} GB seguros){tip}.",
                hw.ram_available_mb as f64 / 1024.0,
                min_free as f64 / 1024.0
            ),
        )
    } else if hw.ram_available_mb < min_free + 2048 {
        (
            "tight".to_string(),
            format!(
                "Memória justa ({:.1} GB livre) · Fila: {} rodando, {} aguardando (máx. {} por vez).",
                hw.ram_available_mb as f64 / 1024.0,
                running_count,
                queued_count,
                max_concurrent
            ),
        )
    } else if running_count > 0 || queued_count > 0 {
        (
            "busy".to_string(),
            format!(
                "Fila organizada · {} rodando, {} aguardando ({} por vez · {:.1} GB RAM livre).",
                running_count,
                queued_count,
                max_concurrent,
                hw.ram_available_mb as f64 / 1024.0
            ),
        )
    } else {
        (
            "smooth".to_string(),
            format!(
                "PC suave · Fila livre ({} por vez · {:.1} GB RAM livre).",
                max_concurrent,
                hw.ram_available_mb as f64 / 1024.0
            ),
        )
    };

    QueueStatus {
        max_concurrent,
        min_free_ram_mb: min_free,
        running_count,
        queued_count,
        running_ids,
        queued_ids,
        ram_free_mb: hw.ram_available_mb,
        ram_total_mb: hw.ram_total_mb,
        vram_free_mb: hw.gpu.as_ref().map(|g| g.vram_free_mb),
        vram_total_mb: hw.gpu.as_ref().map(|g| g.vram_total_mb),
        engine_loaded,
        pressure,
        summary_pt,
    }
}

/// Ranks installed Ollama models as VRAM-friendly coding fallbacks when Magnitude MoE
/// is offline or blocked by the cold-load RAM guard.
/// Skips embedding models and ultra-tiny models (`tiny`, `<=3b`) so coding quality never
/// silently collapses onto `granite4:tiny-h`.
pub(crate) fn rank_ollama_coder_fallbacks(models: &[String]) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut ranked: Vec<(u8, usize, String)> = Vec::new();
    for (idx, raw) in models.iter().enumerate() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if !seen.insert(lower.clone()) {
            continue;
        }
        // SECURITY: Never fall back to Ollama Cloud-backed remote models when local Magnitude fails!
        if lower.contains(":cloud")
            || lower.contains("-cloud")
            || lower.contains("/cloud")
            || lower.ends_with("cloud")
        {
            continue;
        }
        let is_embed = ["embed", "nomic-embed", "bge-", "e5-", "mxbai"]
            .iter()
            .any(|k| lower.contains(k));
        if is_embed {
            continue;
        }
        let is_tiny = lower.contains("tiny")
            || ["0.5b", "1b", "1.5b", "2b", "3b"]
                .iter()
                .any(|tok| lower.contains(&format!(":{tok}")) || lower.contains(&format!("-{tok}")));
        if is_tiny {
            continue;
        }
        let is_huge = ["70b", "72b", "32b", "35b"]
            .iter()
            .any(|tok| lower.contains(&format!(":{tok}")) || lower.contains(&format!("-{tok}")));
        let tier = if lower.contains("rnj-1") {
            0
        } else if lower.contains("qwen3-coder")
            || lower.contains("qwen2.5-coder")
            || lower.contains("qwen3.5:9b")
            || lower.contains("qwen3:8b")
            || lower.contains("qwen3:14b")
        {
            1
        } else if lower.contains("devstral")
            || lower.contains("deepseek-coder")
            || lower.contains("codellama")
            || lower.contains("cogito:14b")
            || lower.contains("starcoder")
        {
            2
        } else if is_huge {
            4
        } else {
            3
        };
        ranked.push((tier, idx, trimmed.to_string()));
    }
    ranked.sort_by_key(|(tier, idx, _)| (*tier, *idx));
    ranked.into_iter().map(|(_, _, m)| m).collect()
}

/// Attempts to pick a fitting loopback Ollama coding model when Magnitude MoE is offline
/// or blocked by the cold-load RAM guard.
async fn try_resolve_magnitude_ollama_fallback(
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
) -> Option<(crate::config::LocalEngineConfig, String)> {
    let coder_cfg = cfg.local_engine.for_coder_role();
    if !crate::config::LocalEngineConfig::is_magnitude_endpoint(&coder_cfg.endpoint) {
        return None;
    }
    let primary_ep =
        EquinoxConfig::normalize_local_endpoint(&cfg.local_engine.endpoint, &cfg.local_engine.mode);
    if !LocalEngineManager::is_loopback_endpoint(&primary_ep)
        || crate::config::LocalEngineConfig::is_magnitude_endpoint(&primary_ep)
    {
        return None;
    }
    let ollama_base =
        crate::config::LocalEngineConfig::ollama_native_api_base_from_endpoint(&primary_ep)?;
    let models = match crate::setup::detect_ollama_models_probe(&ollama_base).await {
        crate::setup::OllamaTagsProbe::Ready(m) => m,
        _ => return None,
    };
    let fresh_ram = crate::config::fresh_ram_available_mb();
    let vram_total = crate::config::detect_hardware().gpu.map(|g| g.vram_total_mb);
    for cand in rank_ollama_coder_fallbacks(&models) {
        let mut fb_eq = cfg.clone();
        fb_eq.local_engine.endpoint = primary_ep.clone();
        fb_eq.local_engine.model = cand.clone();
        fb_eq.local_engine.primary_backend = Some("ollama".to_string());
        fb_eq.local_engine.coder_model = None;
        fb_eq.local_engine.coder_endpoint = None;
        fb_eq.local_engine.coder_backend = Some("ollama".to_string());
        let fb_resident = engine.is_model_resident(&fb_eq.local_engine).await;
        if evaluate_cold_load_ram_admission(&fb_eq, fb_resident, fresh_ram, vram_total).is_ok() {
            return Some((fb_eq.local_engine, cand));
        }
    }
    None
}

async fn acquire_local_queue_slot(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    wo_id: &str,
) -> Result<(QueueSlotGuard, Option<(crate::config::LocalEngineConfig, String)>)> {
    let qs = queue_state();
    let max_conc = cfg.routing.max_concurrent_local_jobs.clamp(1, 3);
    // Fast-fail Queue Depth Gate (<5ms): never let agents stack 3+ serial jobs behind a 1-slot
    // local GPU (which creates 7-13 minute polling loops in Claude/Codex/Gemini).
    let max_total_in_flight = (max_conc + 1).max(2);
    let initial_pos = {
        let mut g = qs.inner.lock().unwrap();
        let already = g.queued_ids.iter().any(|x| x == wo_id) || g.running_ids.iter().any(|x| x == wo_id);
        let current_total = g.queued_ids.len() + g.running_ids.len();
        if !already && current_total >= max_total_in_flight {
            return Err(anyhow!(
                "Fila local ocupada ({} rodando, {} aguardando — ETA >90s). Para evitar espera longa: edite esta fatia direto no frontier OU use `target_engine=\"codex\"` / `\"gemini\"` em vez de empilhar 3+ jobs locais.",
                g.running_ids.len(),
                g.queued_ids.len()
            ));
        }
        if !already {
            g.queued_ids.push_back(wo_id.to_string());
        }
        g.queued_ids.len() + g.running_ids.len()
    };
    if initial_pos > max_conc {
        let _ = db.add_work_order_step(
            wo_id,
            0,
            "queue",
            Some("fifo_queue"),
            &format!("Na fila local (posição #{}, limite {} por vez)", initial_pos.saturating_sub(max_conc), max_conc),
            "Aguardando slot livre na GPU local para evitar travamento ou queda de velocidade.",
            0,
        );
        emit(tx, "queue_updated", json!({"queued": wo_id}));
    }

    let guard = QueueSlotGuard {
        wo_id: wo_id.to_string(),
        tx: tx.clone(),
    };

    // Wait in strict FIFO order for an execution slot
    loop {
        let notified = qs.notify.notified();
        let acquired = {
            let mut g = qs.inner.lock().unwrap();
            let is_front = g.queued_ids.front().map(|x| x == wo_id).unwrap_or(false);
            if is_front && g.running_ids.len() < max_conc {
                g.queued_ids.pop_front();
                g.running_ids.push(wo_id.to_string());
                true
            } else {
                false
            }
        };
        if acquired {
            break;
        }
        notified.await;
    }

    // H-03: Memory/VRAM anti-crash admission guard before cold-loading heavy local weights.
    // Resolve the CODER lane FIRST and only exempt when the exact coder model is confirmed resident on its backend!
    let coder_cfg = cfg.local_engine.for_coder_role();
    let already_loaded = engine.is_model_resident(&coder_cfg).await;
    if !already_loaded {
        let mut waited_checks = 0u8;
        loop {
            let fresh_ram = crate::config::fresh_ram_available_mb();
            let vram_total = crate::config::detect_hardware().gpu.map(|g| g.vram_total_mb);
            let Err((min_ram, spill_mb)) = evaluate_cold_load_ram_admission(cfg, false, fresh_ram, vram_total) else {
                break;
            };
            // Fail fast when RAM deficit is large (> 2 GB short) so agents never stall for 25s+ and PC never freezes!
            let deficit_mb = min_ram.saturating_sub(fresh_ram);
            if deficit_mb > 2048 || waited_checks >= 6 {
                if crate::config::LocalEngineConfig::is_magnitude_endpoint(&coder_cfg.endpoint) {
                    if let Some((fb_cfg, fb_model)) =
                        try_resolve_magnitude_ollama_fallback(cfg, engine).await
                    {
                        let _ = db.add_work_order_step(
                            wo_id,
                            0,
                            "guard",
                            Some("magnitude_ram_fallback"),
                            &format!(
                                "RAM insuficiente para Magnitude ({:.1} GB < {:.1} GB) — usando fallback 100% VRAM em Ollama (`{fb_model}`).",
                                fresh_ram as f64 / 1024.0,
                                min_ram as f64 / 1024.0
                            ),
                            "Fallback automático preservando qualidade de código sem estourar RAM.",
                            0,
                        );
                        emit(tx, "queue_updated", json!({"running": wo_id}));
                        return Ok((guard, Some((fb_cfg, fb_model))));
                    }
                }
                let advice = if spill_mb > 0 {
                    format!(
                        "O modelo atual `{}` é híbrido ({} · usa ~{:.1} GB de RAM além da GPU). Troque em Minhas IAs para um modelo 100% VRAM (Qwen 3.5 9B ou GPT-OSS 20B) ou feche processos pesados, ou conclua esta fatia direto.",
                        cfg.local_engine.coder_model_name(),
                        cfg.estimated_model_placement(vram_total).label_pt(),
                        spill_mb as f64 / 1024.0
                    )
                } else {
                    "Feche processos pesados (ex: múltiplos Vitest em paralelo) ou conclua esta fatia direto.".to_string()
                };
                return Err(anyhow!(
                    "Proteção anti-crash: RAM livre ({:.1} GB) abaixo do mínimo seguro ({:.1} GB) para carregar o modelo local sem travar o PC. {advice}",
                    fresh_ram as f64 / 1024.0,
                    min_ram as f64 / 1024.0
                ));
            }
            if waited_checks == 0 {
                let _ = db.add_work_order_step(
                    wo_id,
                    0,
                    "guard",
                    Some("memory_guard"),
                    &format!("RAM livre justa ({:.1} GB < {:.1} GB)", fresh_ram as f64 / 1024.0, min_ram as f64 / 1024.0),
                    "Aguardando até 15s por folga de memória antes de subir o modelo local (proteção anti-crash).",
                    0,
                );
            }
            waited_checks += 1;
            tokio::time::sleep(Duration::from_millis(2500)).await;
        }
    }

    emit(tx, "queue_updated", json!({"running": wo_id}));
    Ok((guard, None))
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DispatchWorkOrderReq {
    pub title: String,
    pub spec: String,
    pub repo_path: String,
    #[serde(default)]
    pub files_hint: Vec<String>,
    pub verify_cmd: Option<String>,
    #[serde(default)]
    pub use_worktree: Option<bool>,
    #[serde(default = "default_requester")]
    pub requested_by: String,
    pub max_steps: Option<i64>,
    pub escalate_to: Option<String>,
    /// "local" (default, free GPU) | "codex" | "gemini" | "claude" (paid peer subscription CLI)
    #[serde(default)]
    pub target_engine: Option<String>,
}

/// Instant synchronous pre-flight gate (<2ms) called BEFORE spawning a local Work Order
/// so MCP callers NEVER receive a misleading "Queued asynchronously" response for jobs
/// that violate local scope limits or would pile up behind an already-busy local GPU.
#[allow(dead_code)]
pub fn preflight_local_dispatch(
    cfg: &EquinoxConfig,
    repo_path: &str,
    spec: &str,
    files_hint: &[String],
    allow_queue_slot: bool,
) -> Option<String> {
    preflight_local_dispatch_with_spec(cfg, repo_path, spec, files_hint, allow_queue_slot, None)
}

/// Provider-aware pre-flight gate that consults the live Adaptive Offload Frontier (`L0..L4`)
/// and User Resource Budget Envelope for `(provider, active_local_model)`.
pub fn preflight_local_dispatch_for_provider(
    db: &Db,
    cfg: &EquinoxConfig,
    provider: &str,
    repo_path: &str,
    spec: &str,
    files_hint: &[String],
    allow_queue_slot: bool,
) -> Option<String> {
    let allow = crate::adaptive::effective_allowance_for(db, cfg, provider);
    preflight_local_dispatch_with_spec(
        cfg,
        repo_path,
        spec,
        files_hint,
        allow_queue_slot,
        Some(&allow),
    )
}

fn preflight_local_dispatch_with_spec(
    cfg: &EquinoxConfig,
    repo_path: &str,
    spec: &str,
    files_hint: &[String],
    allow_queue_slot: bool,
    allowance: Option<&crate::adaptive::EffectiveAllowance>,
) -> Option<String> {
    let scope_reason = if let Some(al) = allowance {
        assess_local_scope_with_limits(
            repo_path,
            spec,
            files_hint,
            al.spec.max_files,
            al.spec.max_file_lines,
            al.spec.max_spec_chars,
            &al.spec.code,
        )
    } else {
        assess_local_scope(repo_path, spec, files_hint)
    };
    if let Some(scope_reason) = scope_reason {
        return Some(format!(
            "Gate de Escopo (1ms): {scope_reason}. NÃO reenvie nem agende timers — (1) edite direto no frontier, (2) reduza para o nível atual, ou (3) use `target_engine=\"codex\"` / `\"gemini\"`."
        ));
    }
    let max_conc = cfg.routing.max_concurrent_local_jobs.clamp(1, 3);
    let cap = if allow_queue_slot {
        (max_conc + 1).max(2)
    } else {
        max_conc
    };
    if let Ok(g) = queue_state().inner.lock() {
        let total = g.running_ids.len() + g.queued_ids.len();
        if total >= cap {
            return Some(format!(
                "GPU local já está ocupada ({} rodando, {} na fila; limite {max_conc} por vez). NÃO empilhe workers nem crie timers de espera — conclua esta fatia direto no frontier OU delegue via `target_engine=\"codex\"` / `\"gemini\"`.",
                g.running_ids.len(),
                g.queued_ids.len()
            ));
        }
    }
    None
}

/// Instant Scope Gate (<5ms): stops oversized multi-file or large-file mega-specs from
/// burning 4-12 minutes on a local GPU worker beyond its empirically calibrated level.
pub fn assess_local_scope(repo_path: &str, spec: &str, files_hint: &[String]) -> Option<String> {
    assess_local_scope_with_limits(repo_path, spec, files_hint, 3, 600, 2800, "L1")
}

pub fn assess_local_scope_with_limits(
    repo_path: &str,
    spec: &str,
    files_hint: &[String],
    max_files: usize,
    max_file_lines: usize,
    max_spec_chars_base: usize,
    level_code: &str,
) -> Option<String> {
    let eff_max_files = max_files.max(1);
    if files_hint.len() > eff_max_files {
        return Some(format!(
            "{} arquivos em files_hint (limite atual {level_code}: até {eff_max_files} arq.)",
            files_hint.len()
        ));
    }
    let max_spec_chars = if files_hint.len() <= 1 {
        max_spec_chars_base.saturating_add(800)
    } else {
        max_spec_chars_base
    };
    if spec.len() > max_spec_chars {
        return Some(format!(
            "spec muito extensa ({} chars — máx. {max_spec_chars} chars no nível {level_code})",
            spec.len()
        ));
    }
    let repo = Path::new(repo_path);
    for hint in files_hint {
        let lower = hint.to_ascii_lowercase();
        if lower.contains(".test.") || lower.contains(".spec.") || lower.contains("__tests__") {
            continue;
        }
        let candidate = Path::new(hint);
        let full = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            repo.join(hint)
        };
        if full.is_file() {
            if let Ok(text) = std::fs::read_to_string(&full) {
                let lines = text.lines().count();
                if lines > max_file_lines && spec.len() > 1100 {
                    return Some(format!(
                        "arquivo alvo `{hint}` tem {lines} linhas (teto atual {level_code}: {max_file_lines} linhas) com spec de {} chars",
                        spec.len()
                    ));
                }
            }
        }
    }
    None
}

/// Completeness Gate: checks which required `files_hint` paths were never created/edited,
/// preventing false-positive `succeeded` marks when e.g. only 1 of 4 files was touched or a
/// new test file was never created.
pub fn missing_required_files(
    workspace_dir: &Path,
    files_hint: &[String],
    touched_files: &HashSet<String>,
    git_diff: &str,
) -> (Vec<String>, Vec<String>) {
    let mut missing_all = Vec::new();
    let mut missing_tests = Vec::new();
    let diff_norm = git_diff.replace('\\', "/").to_ascii_lowercase();
    let touched_norm: Vec<String> = touched_files
        .iter()
        .map(|s| s.replace('\\', "/").trim_start_matches("./").to_ascii_lowercase())
        .collect();

    for hint in files_hint {
        let h_norm = hint
            .replace('\\', "/")
            .trim_start_matches("./")
            .to_ascii_lowercase();
        if h_norm.is_empty() {
            continue;
        }
        let is_test = h_norm.contains(".test.")
            || h_norm.contains(".spec.")
            || h_norm.contains("_test.")
            || h_norm.contains("__tests__/");
        let in_touched = touched_norm.iter().any(|t| {
            t == &h_norm || t.ends_with(&format!("/{h_norm}")) || h_norm.ends_with(&format!("/{t}"))
        });
        let in_diff = diff_norm.contains(&h_norm);
        let exists_on_disk = {
            let p = Path::new(hint);
            if p.is_absolute() {
                p.is_file()
            } else {
                workspace_dir.join(hint).is_file()
            }
        };

        let satisfied = if is_test {
            (in_touched || in_diff) && exists_on_disk
        } else {
            in_touched || in_diff
        };
        if !satisfied {
            missing_all.push(hint.clone());
            if is_test {
                missing_tests.push(hint.clone());
            }
        }
    }
    (missing_all, missing_tests)
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CompressContextReq {
    pub question: String,
    #[serde(default)]
    pub repo_path: Option<String>,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub raw_text: Option<String>,
    #[serde(default = "default_requester")]
    pub caller_provider: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompressContextResult {
    pub model: String,
    pub summary: String,
    pub raw_chars: usize,
    pub summary_chars: usize,
    pub est_raw_tokens: i64,
    pub est_summary_tokens: i64,
    pub frontier_tokens_saved: i64,
    pub duration_ms: u64,
    pub files_read: Vec<String>,
}

/// Free Local GPU Context Compressor: reads large files, logs, or diffs locally on the GPU
/// and returns a compact 300-600 token surgical dossier for Claude/Codex/Gemini — saving
/// 5k-30k paid frontier input tokens per call with high reliability.
pub async fn compress_context(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    req: CompressContextReq,
) -> Result<CompressContextResult> {
    let t0 = Instant::now();
    let mut bundle = String::new();
    let mut files_read = Vec::new();
    const MAX_TOTAL_CHARS: usize = 34_000;

    let base_dir = req.repo_path.as_deref().map(PathBuf::from);
    for raw_p in req.paths.iter().take(6) {
        if bundle.len() >= MAX_TOTAL_CHARS {
            break;
        }
        let p = Path::new(raw_p);
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else if let Some(ref b) = base_dir {
            b.join(p)
        } else {
            p.to_path_buf()
        };
        if full.is_file() {
            if let Ok(content) = std::fs::read_to_string(&full) {
                let remaining = MAX_TOTAL_CHARS.saturating_sub(bundle.len());
                let numbered: String = content
                    .lines()
                    .enumerate()
                    .map(|(i, l)| format!("{}: {l}", i + 1))
                    .collect::<Vec<_>>()
                    .join("\n");
                let slice: String = numbered.chars().take(remaining.min(12_000)).collect();
                bundle.push_str(&format!("\n=== FILE: {} ===\n{}\n", raw_p, slice));
                files_read.push(raw_p.clone());
            }
        }
    }

    if let Some(raw) = req.raw_text.as_deref() {
        if !raw.trim().is_empty() && bundle.len() < MAX_TOTAL_CHARS {
            let remaining = MAX_TOTAL_CHARS.saturating_sub(bundle.len());
            let slice: String = raw.chars().take(remaining).collect();
            bundle.push_str(&format!("\n=== RAW INPUT / LOG ===\n{}\n", slice));
        }
    }

    if bundle.trim().is_empty() {
        return Err(anyhow!(
            "Nenhum arquivo legível em `paths` e `raw_text` está vazio."
        ));
    }

    let raw_chars = bundle.len();
    let messages = vec![
        json!({
            "role": "system",
            "content": "You are Equinox's fast Local Context Compressor. A frontier AI (Claude/Codex/Gemini) sent large files/logs so it does NOT waste 10k-30k paid context tokens reading them raw. Return ONLY a crisp, dense technical dossier (max 450 words) answering the question: cite EXACT file paths, line numbers, function/symbol names, root causes, and relevant tiny snippets. No fluff, no preamble."
        }),
        json!({
            "role": "user",
            "content": format!("Question / focus:\n{}\n\nSource material:\n{}", req.question, bundle)
        }),
    ];

    // F-H01: Context Compressor is advertised as free local GPU compression ($0) —
    // MUST enforce strict loopback-only execution so private files/logs NEVER leave the machine!
    // R7: If Magnitude coder lane is already warm, reuse it directly instead of evicting VRAM for Ollama.
    let coder_cfg = cfg.local_engine.for_coder_role();
    let use_warm_magnitude = engine.should_defer_background_ollama().await
        && crate::config::LocalEngineConfig::is_magnitude_endpoint(&coder_cfg.endpoint)
        && !coder_cfg.model.trim().is_empty()
        && LocalEngineManager::is_loopback_endpoint(&coder_cfg.endpoint);
    let resp = if use_warm_magnitude {
        match engine
            .chat_loopback_only(&coder_cfg, &messages, None, 0.1, 900)
            .await
        {
            Ok(r) => r,
            Err(_) => engine
                .chat_loopback_only(&cfg.local_engine, &messages, None, 0.1, 900)
                .await
                .context("Local GPU Context Compressor call failed")?,
        }
    } else {
        engine
            .chat_loopback_only(&cfg.local_engine, &messages, None, 0.1, 900)
            .await
            .context("Local GPU Context Compressor call failed")?
    };

    let summary = resp.content.trim().to_string();
    let summary_chars = summary.len();
    let est_raw_tokens = (raw_chars as i64 / 4).max(1);
    let est_summary_tokens = (summary_chars as i64 / 4).max(1);
    let frontier_tokens_saved = est_raw_tokens.saturating_sub(est_summary_tokens);
    let duration_ms = t0.elapsed().as_millis() as u64;

    // N-M03: Never persist raw private compression questions into the global cross-provider transit event bus!
    let _ = db.log_event(
        "context_compress",
        &req.caller_provider,
        &format!(
            "Compressor Local poupou ~{} tokens ({} arq.)",
            frontier_tokens_saved,
            files_read.len()
        ),
        &format!("{} chars -> {} chars (local-only, redacted)", raw_chars, summary_chars),
        resp.prompt_tokens + resp.completion_tokens,
        frontier_tokens_saved,
    );
    emit(
        tx,
        "telemetry_updated",
        json!({"kind": "context_compress", "saved": frontier_tokens_saved}),
    );
    crate::warm_cache::mark_stale_prefix("overview");
    crate::warm_cache::mark_stale_prefix("economics:");

    Ok(CompressContextResult {
        model: resp.model,
        summary,
        raw_chars,
        summary_chars,
        est_raw_tokens,
        est_summary_tokens,
        frontier_tokens_saved,
        duration_ms,
        files_read,
    })
}

fn default_requester() -> String {
    "dashboard".to_string()
}

/// Smart worktree auto-selection when `use_worktree` is omitted:
/// - If `repo` is ALREADY inside a linked git worktree (`<git_root>/.git` is a file),
///   run in-place with scoped diff so the worker sees uncommitted feature files directly.
/// - Otherwise (normal main checkout where `<git_root>/.git` is a directory), isolate edits
///   inside `~/.equinox/worktrees/<wo_id>` so dirty main branches stay untouched until applied.
pub fn should_isolate_worktree(repo: &Path) -> bool {
    match detect_git_toplevel(repo) {
        Ok(GitRepoState::GitRoot(root)) => !root.join(".git").is_file(),
        Ok(GitRepoState::NotAGitRepo) => false,
        // H19-01: Indeterminate Git state fails safe toward isolation (and execution will
        // reject the operational Git error before mutating live checkout).
        Err(_) => true,
    }
}

pub fn create_work_order(db: &Db, cfg: &EquinoxConfig, req: DispatchWorkOrderReq) -> Result<WorkOrder> {
    let now = Utc::now().to_rfc3339();
    let id = format!("wo_{}", &Uuid::new_v4().simple().to_string()[..10]);
    let resolved_use_worktree = req
        .use_worktree
        .unwrap_or_else(|| should_isolate_worktree(Path::new(&req.repo_path)));
    let target_engine = req
        .target_engine
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| matches!(s.as_str(), "local" | "codex" | "gemini" | "claude"))
        .unwrap_or_else(|| "local".to_string());
    let title = derive_work_order_title(&req.title, &req.files_hint, &req.spec);
    let wo = WorkOrder {
        id,
        title: title.clone(),
        spec: req.spec.clone(),
        repo_path: req.repo_path,
        files_hint: req.files_hint.clone(),
        verify_cmd: req.verify_cmd.filter(|s| !s.trim().is_empty()),
        use_worktree: resolved_use_worktree,
        worktree_path: None,
        branch_name: None,
        requested_by: req.requested_by,
        assigned_engine: target_engine.clone(),
        escalate_to: req
            .escalate_to
            .filter(|s| !s.trim().is_empty())
            .or_else(|| Some(cfg.routing.default_escalate_provider.clone())),
        status: "queued".to_string(),
        max_steps: req
            .max_steps
            .unwrap_or(cfg.routing.default_worker_max_steps as i64)
            .clamp(2, 40),
        steps_taken: 0,
        local_tokens_in: 0,
        local_tokens_out: 0,
        frontier_tokens_saved: 0,
        verify_passed: None,
        verify_output: None,
        git_diff: None,
        summary: None,
        error: None,
        local_model: if target_engine == "local" {
            cfg.local_engine.coder_model_name().to_string()
        } else {
            format!("peer:{target_engine}")
        },
        local_model_label: None,
        task_category: classify_task_category(&title, &req.spec, &req.files_hint).to_string(),
        duration_ms: 0,
        diff_lines_added: 0,
        diff_lines_removed: 0,
        tool_errors: 0,
        quality_score: 0,
        audit_report: None,
        verified_patch_sha256: None,
        failure_category: None,
        created_at: now,
        started_at: None,
        finished_at: None,
    };
    db.insert_work_order(&wo)?;
    Ok(wo)
}

pub async fn execute_work_order(
    db: Db,
    cfg: EquinoxConfig,
    engine: LocalEngineManager,
    tx: broadcast::Sender<String>,
    wo_id: String,
) -> Result<WorkOrder> {
    let mut wo = db
        .get_work_order(&wo_id)?
        .ok_or_else(|| anyhow!("Work order {wo_id} not found"))?;

    // Hybrid Architecture — Peer Subscription Offload (codex | gemini | claude)
    // Bypasses local GPU queue and executes directly with frontier-grade quality via sibling CLI!
    if matches!(wo.assigned_engine.as_str(), "codex" | "gemini" | "claude") {
        return execute_peer_work_order(db, cfg, tx, wo).await;
    }

    // Instant Scope Gate (<5ms) — calibrated dynamically per (provider, local_model) via Adaptive Frontier
    let allowance = crate::adaptive::effective_allowance_for(&db, &cfg, &wo.requested_by);
    if let Some(scope_reason) = assess_local_scope_with_limits(
        &wo.repo_path,
        &wo.spec,
        &wo.files_hint,
        allowance.spec.max_files,
        allowance.spec.max_file_lines,
        allowance.spec.max_spec_chars,
        &allowance.spec.code,
    ) {
        wo.status = "failed".to_string();
        wo.failure_category = Some(WorkOrderFailureCategory::ScopeGate);
        wo.error = Some(format!(
            "Gate de Escopo (5ms): {scope_reason}. Para evitar falhas parciais e espera longa: (1) edite direto no frontier, (2) quebre em micro-fatia de 1–2 arquivos, ou (3) reenvie com `target_engine=\"codex\"` ou `\"gemini\"` para delegar a outra assinatura paga."
        ));
        wo.summary = wo.error.clone();
        wo.finished_at = Some(Utc::now().to_rfc3339());
        let _ = db.add_work_order_step(
            &wo.id,
            0,
            "guard",
            Some("scope_gate"),
            "Verificação instantânea de escopo local",
            &scope_reason,
            0,
        );
        db.update_work_order(&wo)?;
        emit(&tx, "work_order_updated", json!({"id": wo.id, "status": "failed"}));
        return Ok(wo);
    }

    // Acquire bounded FIFO queue slot + live RAM admission guard so parallel Claude/Codex/Gemini
    // traffic never thrashes the GPU or freezes the user's machine.
    let (_queue_guard, queue_fallback) = match acquire_local_queue_slot(&db, &cfg, &engine, &tx, &wo.id).await {
        Ok(g) => g,
        Err(e) => {
            wo.status = "failed".to_string();
            wo.failure_category = Some(WorkOrderFailureCategory::Infrastructure);
            wo.error = Some(e.to_string());
            wo.finished_at = Some(Utc::now().to_rfc3339());
            db.update_work_order(&wo)?;
            emit(&tx, "work_order_updated", json!({"id": wo.id, "status": "failed"}));
            return Ok(wo);
        }
    };

    wo.status = "running".to_string();
    wo.started_at = Some(Utc::now().to_rfc3339());
    db.update_work_order(&wo)?;
    emit(&tx, "work_order_updated", json!({"id": wo.id, "status": "running"}));

    // M14-01: Single absolute SLA deadline starting BEFORE workspace prep, preloading, LLM calls, and verification!
    const LOCAL_HARD_SLA_SECS: u64 = 180;
    const MAGNITUDE_HARD_SLA_SECS: u64 = 420;
    const MAGNITUDE_STEP1_CAP_SECS: u64 = 285;
    let mut coder_engine_cfg = cfg.local_engine.for_coder_role();
    let mut is_magnitude_lane =
        crate::config::LocalEngineConfig::is_magnitude_endpoint(&coder_engine_cfg.endpoint);
    let mut used_magnitude_fallback = false;
    let mut hard_sla_secs = if is_magnitude_lane {
        MAGNITUDE_HARD_SLA_SECS
    } else {
        LOCAL_HARD_SLA_SECS
    };
    let mut step1_cap_secs = if is_magnitude_lane {
        MAGNITUDE_STEP1_CAP_SECS
    } else {
        85
    };
    let mut wo_started_at = Instant::now();
    let mut hard_deadline = wo_started_at + Duration::from_secs(hard_sla_secs);

    if let Some((fb_cfg, fb_model)) = queue_fallback {
        coder_engine_cfg = fb_cfg;
        is_magnitude_lane = false;
        used_magnitude_fallback = true;
        hard_sla_secs = LOCAL_HARD_SLA_SECS;
        step1_cap_secs = 85;
        hard_deadline = wo_started_at + Duration::from_secs(hard_sla_secs);
        wo.local_model = fb_model;
        wo.local_model_label = None;
        let _ = db.update_work_order(&wo);
        append_run_trace_event(
            &wo.id,
            json!({
                "event": "magnitude_fallback",
                "ts": Utc::now().to_rfc3339(),
                "reason": "ram_guard",
                "fallback_model": wo.local_model,
            }),
        );
    }

    prune_old_run_logs(100);
    append_run_trace_event(
        &wo.id,
        json!({
            "event": "run_start",
            "ts": Utc::now().to_rfc3339(),
            "wo_id": wo.id,
            "title": wo.title,
            "repo_path": wo.repo_path,
            "model": coder_engine_cfg.model,
            "endpoint": coder_engine_cfg.endpoint,
            "is_magnitude_lane": is_magnitude_lane,
            "hard_sla_secs": hard_sla_secs,
            "step1_cap_secs": step1_cap_secs,
            "use_worktree": wo.use_worktree,
            "files_hint": wo.files_hint,
            "verify_cmd": wo.verify_cmd,
        }),
    );

    let repo = PathBuf::from(&wo.repo_path);
    if !repo.exists() {
        wo.status = "failed".to_string();
        wo.failure_category = Some(WorkOrderFailureCategory::Infrastructure);
        wo.error = Some(format!("Repository path does not exist: {}", wo.repo_path));
        wo.finished_at = Some(Utc::now().to_rfc3339());
        db.update_work_order(&wo)?;
        emit(&tx, "work_order_updated", json!({"id": wo.id, "status": "failed"}));
        return Ok(wo);
    }

    // H19-01: Fallible Git discovery distinguishes a confirmed non-Git directory from an
    // operational Git failure (corrupt `.git`, dubious ownership, missing binary, IO error).
    // Indeterminate repository state ALWAYS fails closed as Infrastructure!
    let git_root = match detect_git_toplevel(&repo) {
        Ok(GitRepoState::GitRoot(root)) => Some(root),
        Ok(GitRepoState::NotAGitRepo) => None,
        Err(e) => {
            wo.verify_passed = Some(false);
            mark_work_order_failed(
                &mut wo,
                WorkOrderFailureCategory::Infrastructure,
                format!("Falha ao determinar estado Git do repositório (abortado para proteger o checkout): {e}"),
            );
            wo.finished_at = Some(Utc::now().to_rfc3339());
            db.update_work_order(&wo)?;
            emit(&tx, "work_order_updated", json!({"id": wo.id, "status": "failed"}));
            return Ok(wo);
        }
    };
    let is_git = git_root.is_some();
    let repo_subpath = git_root
        .as_ref()
        .and_then(|root| {
            let c_root = std::fs::canonicalize(root).ok()?;
            let c_repo = std::fs::canonicalize(&repo).ok()?;
            c_repo.strip_prefix(&c_root).ok().map(PathBuf::from)
        })
        .unwrap_or_default();
    let workspace_dir = if wo.use_worktree {
        if let Some(ref root) = git_root {
            match create_git_worktree(root, &wo.id) {
                Ok((wt_path, branch)) => {
                    wo.worktree_path = Some(wt_path.to_string_lossy().to_string());
                    wo.branch_name = Some(branch.clone());
                    db.update_work_order(&wo)?;
                    let candidate_ws = if repo_subpath.as_os_str().is_empty() {
                        wt_path.clone()
                    } else {
                        wt_path.join(&repo_subpath)
                    };
                    let effective_ws = match validate_isolated_workspace(&wt_path, &candidate_ws) {
                        Ok(canon) => canon,
                        Err(e) => {
                            let msg = format!(
                                "Subdiretório isolado indisponível na worktree (execução abortada para proteger o repositório principal): {e}"
                            );
                            wo.status = "failed".to_string();
                            wo.failure_category = Some(WorkOrderFailureCategory::Infrastructure);
                            wo.verify_passed = Some(false);
                            wo.error = Some(msg);
                            wo.finished_at = Some(Utc::now().to_rfc3339());
                            db.update_work_order(&wo)?;
                            emit(&tx, "work_order_updated", json!({"id": wo.id, "status": "failed"}));
                            return Ok(wo);
                        }
                    };
                    if effective_ws != wt_path {
                        hydrate_godot_worktree_metadata(&repo, &effective_ws);
                    }
                    let _ = db.add_work_order_step(
                        &wo.id,
                        0,
                        "harness",
                        Some("git_worktree"),
                        &format!("Isolate worktree on branch {branch}"),
                        &format!("Worktree ready at {}", effective_ws.display()),
                        0,
                    );
                    if !wo.files_hint.is_empty() {
                        match overlay_dirty_hint_files_into_worktree(
                            root,
                            &repo,
                            &wt_path,
                            &effective_ws,
                            &wo.files_hint,
                        ) {
                            Ok(synced) if !synced.is_empty() => {
                                let _ = db.add_work_order_step(
                                    &wo.id,
                                    0,
                                    "harness",
                                    Some("worktree_overlay"),
                                    &format!("Synced {} uncommitted file(s) into worktree baseline", synced.len()),
                                    &synced.join(", "),
                                    0,
                                );
                            }
                            Ok(_) => {}
                            Err(e) => {
                                let _ = db.add_work_order_step(
                                    &wo.id,
                                    0,
                                    "harness",
                                    Some("worktree_overlay"),
                                    "Skipped baseline overlay due to error",
                                    &e.to_string(),
                                    0,
                                );
                            }
                        }
                    }
                    effective_ws
                }
                Err(e) => {
                    let msg = format!(
                        "Falha ao isolar git worktree (execução abortada para proteger o repositório principal): {e}"
                    );
                    let _ = db.add_work_order_step(
                        &wo.id,
                        0,
                        "harness",
                        Some("git_worktree"),
                        "Attempted isolated git worktree",
                        &msg,
                        0,
                    );
                    wo.status = "failed".to_string();
                    wo.failure_category = Some(WorkOrderFailureCategory::Infrastructure);
                    wo.verify_passed = Some(false);
                    wo.error = Some(msg);
                    wo.finished_at = Some(Utc::now().to_rfc3339());
                    db.update_work_order(&wo)?;
                    emit(&tx, "work_order_updated", json!({"id": wo.id, "status": "failed"}));
                    return Ok(wo);
                }
            }
        } else {
            let msg = format!(
                "Worktree isolado solicitado, mas `{}` não é um repositório Git válido (execução abortada para proteger os arquivos ao vivo).",
                repo.display()
            );
            wo.status = "failed".to_string();
            wo.failure_category = Some(WorkOrderFailureCategory::Infrastructure);
            wo.verify_passed = Some(false);
            wo.error = Some(msg);
            wo.finished_at = Some(Utc::now().to_rfc3339());
            db.update_work_order(&wo)?;
            emit(&tx, "work_order_updated", json!({"id": wo.id, "status": "failed"}));
            return Ok(wo);
        }
    } else {
        if let Some(ref root) = git_root {
            let reason = if root.join(".git").is_file() {
                "Auto in-place inside linked feature worktree (sees uncommitted files; scoped diff)"
            } else {
                "In-place execution requested (scoped diff)"
            };
            let _ = db.add_work_order_step(
                &wo.id,
                0,
                "harness",
                Some("workspace_mode"),
                reason,
                &format!("Workspace: {}", repo.display()),
                0,
            );
        }
        repo.clone()
    };
    let effective_repo_root = git_root.clone().unwrap_or_else(|| repo.clone());

    let repo_filter_str = effective_repo_root.to_string_lossy().to_string();
    // C2-H02: Derive deterministic collision-free scope key (`repo:<hash>:<basename>`) instead of
    // bare `repo.file_name()` so `D:/CompanyA/Equinox` and `D:/CompanyB/Equinox` NEVER collide!
    let scope = crate::config::canonical_repo_scope(&repo_filter_str);
    let digest = brain::build_compact_digest_for_repo(
        &db,
        Some(&scope),
        Some(&repo_filter_str),
        "local",
        2400,
    )
    .map(|d| d.markdown)
    .unwrap_or_default();

    let system_prompt = format!(
        r#"You are the Equinox Local Execution Harness (Harness² Worker).
A frontier planner (or operator) has already designed the specification below. Your job is to execute it faithfully, cleanly, and with minimal wasted steps inside the workspace.

Rules:
1. Always inspect existing files with `read_file` or `search_text` before editing. Note that `read_file` prints 1-based line numbers (`42: code`).
2. For modifying existing files, PREFER `replace_lines(path, start_line, end_line, new_text)` using the exact line numbers from `read_file` (never include line-number prefixes in `new_text`). You may also use `patch_file` for targeted snippet replacements, or `write_file` for creating new files (or rewriting small files <= 250 lines).
3. Never touch files outside the workspace. Never invent tests or skip requirements.
4. When a verification command is provided, run `run_verify` after your edits and fix any failures before calling `finish`.
5. When done, call `finish` with a concise, accurate summary of what changed and verification status.

{digest}"#
    );

    let files_hint_str = if wo.files_hint.is_empty() {
        "None specified (discover via list_files/search_text)".to_string()
    } else {
        wo.files_hint.join(", ")
    };
    let verify_hint = wo
        .verify_cmd
        .clone()
        .unwrap_or_else(|| "None specified".to_string());

    // Cycle 14 / H14-02: Bounded single-handle containment-safe preloading of up to 2 small target files
    // (combined <= 12 KB and <= 240 lines total, rejecting symlinks, growth races, and NUL/binary bytes)
    // so the local coder can edit on Step 1 without blowing up Ollama's 8k–16k context window!
    let mut preloaded_files_block = String::new();
    const MAX_PRELOAD_TOTAL_BYTES: usize = 12_000;
    const MAX_PRELOAD_TOTAL_LINES: usize = 240;
    let mut preload_bytes_used = 0usize;
    let mut preload_lines_used = 0usize;
    if !wo.files_hint.is_empty() && wo.files_hint.len() <= 2 {
        for hint in &wo.files_hint {
            let rem_bytes = MAX_PRELOAD_TOTAL_BYTES.saturating_sub(preload_bytes_used);
            if rem_bytes < 256 || preload_lines_used >= MAX_PRELOAD_TOTAL_LINES {
                break;
            }
            if let Ok(Some(text)) = read_file_contained_bounded(
                &workspace_dir,
                Some(&effective_repo_root),
                hint,
                rem_bytes,
            ) {
                let line_count = text.lines().count();
                if line_count > 0 && preload_lines_used + line_count <= MAX_PRELOAD_TOTAL_LINES {
                    let numbered: String = text
                        .lines()
                        .enumerate()
                        .map(|(i, l)| format!("{}: {l}", i + 1))
                        .collect::<Vec<_>>()
                        .join("\n");
                    preload_bytes_used += text.len();
                    preload_lines_used += line_count;
                    preloaded_files_block.push_str(&format!(
                        "\n\n### Preloaded File `{hint}` ({line_count} lines — ready for `replace_lines`)\n```\n{numbered}\n```"
                    ));
                }
            }
        }
    }

    let user_prompt = format!(
        "## Work Order: {}\n\n### Specification\n{}\n\n### Target Files Hint\n{}\n\n### Verification Command\n{}{}\n\nExecute this specification inside the workspace now. If the target file is already preloaded above, call `replace_lines`/`patch_file`/`write_file` directly on your first step.",
        wo.title, wo.spec, files_hint_str, verify_hint, preloaded_files_block
    );

    let mut messages = vec![
        json!({"role": "system", "content": system_prompt}),
        json!({"role": "user", "content": user_prompt}),
    ];
    let tools = worker_tool_schemas();

    let mut finished_summary: Option<String> = None;
    let mut last_verify_passed: Option<bool> = None;
    let mut last_optional_verify_passed: Option<bool> = None;
    let mut last_verify_output: Option<String> = None;
    let mut last_verify_failure_category: Option<WorkOrderFailureCategory> = None;
    let mut last_verified_patch_sha: Option<String> = None;
    let mut in_place_verify_digest: Option<String> = None;
    // M-08 + C2-M06: Track edit/verify generations AND outstanding optional failure obligation separately!
    let mut edit_gen: u64 = 0;
    let mut official_verify_gen: Option<u64> = None;
    let mut optional_verify_gen: Option<u64> = None;
    let mut had_optional_verify_failure = false;
    let mut touched_files: HashSet<String> = HashSet::new();
    let mut tool_lines_added: i64 = 0;
    let mut tool_lines_removed: i64 = 0;
    let mut nudged_to_edit = false;
    let mut nudged_premature_stop = false;
    let mut nudged_empty_turn_count: u8 = 0;
    let mut nudged_repeat_loop_count: u8 = 0;
    let mut nudged_completeness_count: u8 = 0;
    let mut nudged_verify_repair_count: u8 = 0;
    let mut retried_step_timeout = false;
    let mut tool_errors_count: i64 = 0;
    // C12-M15: When a coder lane or explicit external engine is configured, pin execution strictly
    // to the requested model so runtime dispatch agrees with `coder_model_present` / `coder_ready`
    // and NEVER silently executes an unrelated advertised model!
    let pin_coder_lane = cfg
        .local_engine
        .coder_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some()
        || cfg.local_engine.coder_endpoint.is_some()
        || cfg.local_engine.coder_backend.is_some()
        || coder_engine_cfg.mode == "external";
    if wo.local_model.trim().is_empty() {
        wo.local_model = coder_engine_cfg.model.clone();
    }
    if wo.task_category.trim().is_empty() || wo.task_category == "other" {
        wo.task_category = classify_task_category(&wo.title, &wo.spec, &wo.files_hint).to_string();
    }

    for step in 1..=wo.max_steps {
        let remaining_sla = hard_deadline.saturating_duration_since(Instant::now());
        if remaining_sla.is_zero() {
            // Cycle 14 / M14-02: Only preserve verified work on SLA timeout if worktree/in-place snapshot hasn't drifted!
            let in_place_unchanged = wo.worktree_path.is_some()
                || (in_place_verify_digest.is_some()
                    && compute_touched_files_digest(&workspace_dir, &touched_files) == in_place_verify_digest);
            if last_verify_passed == Some(true)
                && official_verify_gen == Some(edit_gen)
                && !touched_files.is_empty()
                && in_place_unchanged
            {
                finished_summary = Some(format!(
                    "Verified edits completed cleanly ({} steps; finalization hit SLA timeout).",
                    wo.steps_taken
                ));
                break;
            }
            let sla_msg = format!(
                "SLA local de {hard_sla_secs}s atingido ({} passos concluídos) — worker encerrado automaticamente para não fazer você esperar; conclua esta fatia direto no frontier sem reenviar.",
                wo.steps_taken
            );
            // M19-03 + M20-02: Preserve any outstanding verification infrastructure failure category
            // until a subsequent edit or passing retry supersedes it! Only apply the step-count
            // heuristic when model execution itself caused the timeout.
            let sla_cat = last_verify_failure_category.unwrap_or_else(|| {
                if wo.steps_taken == 0 {
                    WorkOrderFailureCategory::Infrastructure
                } else {
                    WorkOrderFailureCategory::ModelQuality
                }
            });
            mark_work_order_failed(&mut wo, sla_cat, sla_msg);
            let _ = db.add_work_order_step(
                &wo.id,
                step,
                "guard",
                Some("sla_timeout"),
                &format!("Hard SLA wall-clock cap ({hard_sla_secs}s)"),
                wo.error.as_deref().unwrap_or("SLA timeout"),
                0,
            );
            append_run_trace_event(
                &wo.id,
                json!({
                    "event": "sla_timeout",
                    "ts": Utc::now().to_rfc3339(),
                    "step": step,
                    "hard_sla_secs": hard_sla_secs,
                    "steps_taken": wo.steps_taken,
                    "elapsed_ms": wo_started_at.elapsed().as_millis() as i64,
                }),
            );
            break;
        }
        // Cycle 14: Compact older large tool outputs (e.g. previous `read_file` dumps) once history grows
        // past 6 messages so KV cache & prompt tokens stay small (~3k instead of 30k)!
        if messages.len() > 6 {
            let keep_from = messages.len().saturating_sub(4);
            for m in &mut messages[2..keep_from] {
                if m.get("role").and_then(|v| v.as_str()) == Some("tool") {
                    if let Some(c) = m.get("content").and_then(|v| v.as_str()) {
                        if c.len() > 1200 {
                            m["content"] = json!("[earlier file/tool output compacted to keep context fast — re-read if needed]");
                        }
                    }
                }
            }
        }
        // R2-MAG + Telemetry Fix: Magnitude 36.8 GB MoE cold-loads CUDA weights + first prefill
        // in ~105-155s on step 1, while warm turns finish in <1-15s.
        let step_cap_secs = if is_magnitude_lane {
            if step == 1 || wo.steps_taken == 0 { MAGNITUDE_STEP1_CAP_SECS } else { 95 }
        } else {
            85
        };
        let step_timeout = remaining_sla.min(Duration::from_secs(step_cap_secs));
        let t0 = Instant::now();
        let step_temp: f32 = if last_verify_passed == Some(false) || tool_errors_count > 0 {
            0.25
        } else {
            0.12
        };
        let resp = match tokio::time::timeout(
            step_timeout,
            engine.chat_for_coder_lane(
                &coder_engine_cfg,
                pin_coder_lane,
                &messages,
                Some(&tools),
                step_temp,
                3072,
            ),
        )
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                let err_s = e.to_string();
                if !used_magnitude_fallback
                    && is_magnitude_lane
                    && step == 1
                    && touched_files.is_empty()
                    && (err_s.contains("está offline")
                        || err_s.contains("Proteção anti-crash: RAM livre")
                        || err_s.contains("WDDM VRAM guard"))
                {
                    if let Some((fb_cfg, fb_model)) =
                        try_resolve_magnitude_ollama_fallback(&cfg, &engine).await
                    {
                        used_magnitude_fallback = true;
                        coder_engine_cfg = fb_cfg;
                        is_magnitude_lane = false;
                        hard_sla_secs = LOCAL_HARD_SLA_SECS;
                        wo_started_at = Instant::now();
                        hard_deadline = wo_started_at + Duration::from_secs(hard_sla_secs);
                        wo.started_at = Some(Utc::now().to_rfc3339());
                        wo.local_model = fb_model.clone();
                        wo.local_model_label = None;
                        let _ = db.update_work_order(&wo);
                        let _ = db.add_work_order_step(
                            &wo.id,
                            step,
                            "guard",
                            Some("magnitude_runtime_fallback"),
                            &format!(
                                "Magnitude indisponível no passo 1 — usando fallback Ollama (`{fb_model}`)"
                            ),
                            &err_s,
                            t0.elapsed().as_millis() as i64,
                        );
                        append_run_trace_event(
                            &wo.id,
                            json!({
                                "event": "magnitude_fallback",
                                "ts": Utc::now().to_rfc3339(),
                                "reason": "runtime_step1_error",
                                "error": err_s,
                                "fallback_model": fb_model,
                            }),
                        );
                        continue;
                    }
                }
                // M14-02 + M17-05: Record backend/transport failures with explicit Infrastructure category
                // so AIMD never demotes local model complexity due to Ollama/daemon HTTP/network failures!
                wo.error = Some(err_s.clone());
                wo.status = "failed".to_string();
                wo.failure_category = Some(WorkOrderFailureCategory::Infrastructure);
                let _ = db.add_work_order_step(
                    &wo.id,
                    step,
                    "local_llm",
                    None,
                    "Invoke local model",
                    &format!("ERROR: {err_s}"),
                    t0.elapsed().as_millis() as i64,
                );
                append_run_trace_event(
                    &wo.id,
                    json!({
                        "event": "llm_error",
                        "ts": Utc::now().to_rfc3339(),
                        "step": step,
                        "duration_ms": t0.elapsed().as_millis() as i64,
                        "error": err_s,
                    }),
                );
                break;
            }
            Err(_) => {
                let elapsed_step_s = t0.elapsed().as_secs();
                let rem_after = hard_deadline.saturating_duration_since(Instant::now()).as_secs();
                let in_place_unchanged = wo.worktree_path.is_some()
                    || (in_place_verify_digest.is_some()
                        && compute_touched_files_digest(&workspace_dir, &touched_files) == in_place_verify_digest);
                let official_complete = last_verify_passed == Some(true)
                    && official_verify_gen == Some(edit_gen)
                    && !touched_files.is_empty()
                    && in_place_unchanged;
                let unverified_hint_complete = wo.verify_cmd.is_none()
                    && !had_optional_verify_failure
                    && !touched_files.is_empty()
                    && {
                        let (missing_all, missing_tests) =
                            missing_required_files(&workspace_dir, &wo.files_hint, &touched_files, "");
                        !files_hint_is_incomplete(&wo.files_hint, &missing_all, &missing_tests)
                    };
                if official_complete || unverified_hint_complete {
                    finished_summary = Some(if official_complete {
                        format!(
                            "Verified edits completed cleanly ({} steps; final turn timed out).",
                            wo.steps_taken
                        )
                    } else {
                        format!(
                            "Edited {} (finalization turn timed out at {}s; no verify_cmd configured).",
                            touched_files.iter().cloned().collect::<Vec<_>>().join(", "),
                            elapsed_step_s
                        )
                    });
                    break;
                }
                if !retried_step_timeout && rem_after >= 45 && step < wo.max_steps {
                    retried_step_timeout = true;
                    let note = format!(
                        "Passo {step} excedeu {elapsed_step_s}s (ex.: carregamento inicial do modelo) — tentando novamente com {rem_after}s restantes no SLA."
                    );
                    let _ = db.add_work_order_step(
                        &wo.id,
                        step,
                        "guard",
                        Some("step_timeout_retry"),
                        "Retried after slow model turn",
                        &note,
                        t0.elapsed().as_millis() as i64,
                    );
                    append_run_trace_event(
                        &wo.id,
                        json!({
                            "event": "step_timeout_retry",
                            "ts": Utc::now().to_rfc3339(),
                            "step": step,
                            "duration_ms": t0.elapsed().as_millis() as i64,
                            "remaining_sla_secs": rem_after,
                        }),
                    );
                    continue;
                }
                let msg = if rem_after > 15 {
                    format!(
                        "Tempo limite do passo {step} ({elapsed_step_s}s) atingido — worker interrompido para não travar a sessão; conclua esta fatia direto no frontier."
                    )
                } else {
                    format!(
                        "SLA local de {hard_sla_secs}s atingido durante o passo {step} — worker interrompido para não travar a sessão; conclua direto no frontier sem reenviar."
                    )
                };
                let sla_cat = last_verify_failure_category.unwrap_or_else(|| {
                    if wo.steps_taken == 0 {
                        WorkOrderFailureCategory::Infrastructure
                    } else {
                        WorkOrderFailureCategory::ModelQuality
                    }
                });
                mark_work_order_failed(&mut wo, sla_cat, msg.clone());
                let _ = db.add_work_order_step(
                    &wo.id,
                    step,
                    "guard",
                    Some("sla_timeout"),
                    if rem_after > 15 { "Per-step timeout" } else { "Hard SLA wall-clock cap" },
                    &msg,
                    t0.elapsed().as_millis() as i64,
                );
                append_run_trace_event(
                    &wo.id,
                    json!({
                        "event": "sla_timeout",
                        "ts": Utc::now().to_rfc3339(),
                        "step": step,
                        "duration_ms": t0.elapsed().as_millis() as i64,
                        "remaining_sla_secs": rem_after,
                        "error": msg,
                    }),
                );
                break;
            }
        };

        let llm_ms = t0.elapsed().as_millis() as i64;
        wo.steps_taken = step;
        wo.local_tokens_in += resp.prompt_tokens;
        wo.local_tokens_out += resp.completion_tokens;
        if !resp.model.trim().is_empty() {
            wo.local_model = resp.model.clone();
        }
        {
            let tok_per_sec = if llm_ms > 0 {
                (resp.completion_tokens as f64) / (llm_ms as f64 / 1000.0)
            } else {
                0.0
            };
            let tool_names: Vec<&str> = resp.tool_calls.iter().map(|t| t.name.as_str()).collect();
            let tool_list = if tool_names.is_empty() {
                "text_only".to_string()
            } else {
                tool_names.join(", ")
            };
            let model_label = crate::config::resolve_magnitude_model_label(&wo.local_model)
                .unwrap_or_else(|| wo.local_model.clone());
            let reply_preview = truncate(resp.content.trim(), 220);
            let preview_suffix = if reply_preview.is_empty() {
                String::new()
            } else {
                format!(" | {}", reply_preview.replace('\n', " "))
            };
            let input_summary = format!(
                "prompt={} tok · tools={} ({}) · temp={:.2}",
                resp.prompt_tokens,
                resp.tool_calls.len(),
                tool_list,
                step_temp
            );
            let output_summary = format!(
                "out={} tok · {:.1} tok/s · {:.1}s{}",
                resp.completion_tokens,
                tok_per_sec,
                llm_ms as f64 / 1000.0,
                preview_suffix
            );
            let _ = db.add_work_order_step(
                &wo.id,
                step,
                "local_llm",
                Some(&model_label),
                &input_summary,
                &output_summary,
                llm_ms,
            );
            append_run_trace_event(
                &wo.id,
                json!({
                    "event": "llm_turn",
                    "ts": Utc::now().to_rfc3339(),
                    "step": step,
                    "model": wo.local_model,
                    "model_label": model_label,
                    "prompt_tokens": resp.prompt_tokens,
                    "completion_tokens": resp.completion_tokens,
                    "duration_ms": llm_ms,
                    "tok_per_sec": (tok_per_sec * 10.0).round() / 10.0,
                    "temp": step_temp,
                    "tool_calls": tool_names,
                    "reply_preview": reply_preview,
                }),
            );
        }

        if resp.tool_calls.is_empty() {
            let trimmed = resp.content.trim();
            let lower = trimmed.to_ascii_lowercase();
            let is_repeat_loop = is_degenerate_repetition(trimmed);
            let edited_since_official = edit_gen > 0 && official_verify_gen != Some(edit_gen);
            let verify_currently_failing = verify_failure_is_fresh(
                edit_gen,
                official_verify_gen,
                last_verify_passed,
                optional_verify_gen,
                last_optional_verify_passed,
            );
            let looks_mid_task = !trimmed.is_empty()
                && trimmed.len() < 260
                && (trimmed.ends_with(':')
                    || lower.starts_with("now i ")
                    || lower.starts_with("next i ")
                    || lower.starts_with("next, ")
                    || lower.starts_with("let me ")
                    || lower.starts_with("agora vou"));
            let unverified_edits = (edited_since_official && wo.verify_cmd.is_some())
                || (had_optional_verify_failure && optional_verify_gen != Some(edit_gen));
            let rem_secs_turn = hard_deadline.saturating_duration_since(Instant::now()).as_secs();

            // Recovery 1: Empty/no-tool turn before editing OR degenerate repetition loop (own budget — L16-01!) OR prose-only turn while verification is failing!
            let can_nudge_repeat = is_repeat_loop && nudged_repeat_loop_count < 2;
            let can_nudge_other = !is_repeat_loop
                && (touched_files.is_empty() || verify_currently_failing || unverified_edits)
                && nudged_empty_turn_count < 2;
            if (can_nudge_repeat || can_nudge_other)
                && step < wo.max_steps
                && rem_secs_turn >= 18
            {
                if is_repeat_loop {
                    nudged_repeat_loop_count += 1;
                } else {
                    nudged_empty_turn_count += 1;
                }
                let nudge_msg = if is_repeat_loop {
                    let err_tail = if !verify_currently_failing {
                        String::new()
                    } else {
                        last_verify_output
                            .as_deref()
                            .map(|o| truncate(o.trim(), 450))
                            .unwrap_or_default()
                    };
                    format!(
                        "Your previous reply got stuck repeating thoughts without emitting a tool call. STOP writing THOUGHT prose. {} {}",
                        if unverified_edits {
                            "You have unverified edits — call `run_verify` NOW to confirm your latest changes.".to_string()
                        } else {
                            format!("Call `read_file` or `write_file`/`patch_file` RIGHT NOW to fix {files_hint_str}, then call `run_verify`.")
                        },
                        if err_tail.is_empty() { String::new() } else { format!("\nLast verify output:\n{err_tail}") }
                    )
                } else if unverified_edits {
                    "You have unverified edits — call `run_verify` NOW to confirm your latest changes before concluding.".to_string()
                } else if verify_currently_failing {
                    let err_tail = last_verify_output
                        .as_deref()
                        .map(|o| truncate(o.trim(), 450))
                        .unwrap_or_else(|| "Verification failed.".to_string());
                    format!(
                        "Verification is still failing and you emitted no tool call. Emit a `patch_file`, `replace_lines`, or `write_file` tool call NOW to fix {}, then call `run_verify`.\nLast verify output:\n{err_tail}",
                        files_hint_str
                    )
                } else if trimmed.is_empty() {
                    format!(
                        "Your previous turn produced no valid tool call (likely malformed JSON escaping inside write_file/replace_lines/patch_file arguments). Retry now: invoke `replace_lines`, `write_file`, or `patch_file` with strictly valid JSON escaping (use \\n for newlines and \\\" for quotes) for target: {}.",
                        files_hint_str
                    )
                } else {
                    format!(
                        "You replied in plain text without editing any file (0 files modified). Do NOT paste code in chat — invoke `replace_lines` (for existing files), `write_file` (for new/small files), or `patch_file` directly right now for: {}.",
                        files_hint_str
                    )
                };
                // Never feed 16KB degenerate repetition spam back into context (it reinforces the loop!)
                if !trimmed.is_empty() && !is_repeat_loop {
                    messages.push(json!({
                        "role": "assistant",
                        "content": truncate(trimmed, 400)
                    }));
                } else if is_repeat_loop {
                    messages.push(json!({
                        "role": "assistant",
                        "content": "[previous repetitive response omitted]"
                    }));
                }
                messages.push(json!({
                    "role": "user",
                    "content": nudge_msg
                }));
                let _ = db.add_work_order_step(
                    &wo.id,
                    step,
                    "guard",
                    Some(if is_repeat_loop { "repetition_loop_recovery" } else { "empty_turn_retry" }),
                    if is_repeat_loop { "Broke local model repetition loop" } else { "Recovered empty/no-tool turn" },
                    &truncate(&nudge_msg, 320),
                    t0.elapsed().as_millis() as i64,
                );
                continue;
            }

            if !nudged_premature_stop && step < wo.max_steps && rem_secs_turn >= 18 && (looks_mid_task || unverified_edits) {
                nudged_premature_stop = true;
                messages.push(json!({
                    "role": "assistant",
                    "content": truncate(trimmed, 400)
                }));
                messages.push(json!({
                    "role": "user",
                    "content": "Do not stop mid-task. Finish your remaining replace_lines/patch_file/write_file edits and call run_verify now before writing your final summary."
                }));
                continue;
            }

            // Model replied with plain text (no tool calls) — treat as final summary (sanitized!)
            let summary = if trimmed.is_empty() {
                "Local worker ended turn without tool calls.".to_string()
            } else {
                sanitize_worker_summary(trimmed)
            };
            let _ = db.add_work_order_step(
                &wo.id,
                step,
                "local_llm",
                Some("final_message"),
                "Model response",
                &truncate(&summary, 500),
                t0.elapsed().as_millis() as i64,
            );
            finished_summary = Some(summary);
            break;
        }

        // Append assistant message with tool_calls
        let tc_json: Vec<Value> = resp
            .tool_calls
            .iter()
            .map(|tc| {
                json!({
                    "id": tc.id,
                    "type": "function",
                    "function": {
                        "name": tc.name,
                        "arguments": serde_json::to_string(&tc.arguments).unwrap_or_else(|_| "{}".into())
                    }
                })
            })
            .collect();
        messages.push(json!({
            "role": "assistant",
            "content": resp.content,
            "tool_calls": tc_json
        }));

        let mut stop_loop = false;
        // When a model emits multiple `replace_lines` calls on the same file in a single turn,
        // all line numbers refer to the file BEFORE that turn. Apply them in descending `start_line`
        // order (bottom-to-top) so earlier edits never shift later line numbers!
        let mut ordered_indices: Vec<usize> = (0..resp.tool_calls.len()).collect();
        let has_multi_replace = resp
            .tool_calls
            .iter()
            .filter(|tc| tc.name == "replace_lines")
            .count()
            > 1;
        if has_multi_replace {
            ordered_indices.sort_by(|&a, &b| {
                let ta = &resp.tool_calls[a];
                let tb = &resp.tool_calls[b];
                if ta.name == "replace_lines" && tb.name == "replace_lines" {
                    let pa = ta.arguments.get("path").and_then(|v| v.as_str()).unwrap_or("");
                    let pb = tb.arguments.get("path").and_then(|v| v.as_str()).unwrap_or("");
                    if pa == pb {
                        let sa = ta.arguments.get("start_line").and_then(|v| v.as_u64()).unwrap_or(0);
                        let sb = tb.arguments.get("start_line").and_then(|v| v.as_u64()).unwrap_or(0);
                        return sb.cmp(&sa);
                    }
                }
                a.cmp(&b)
            });
        }
        for idx in ordered_indices {
            let tc = &resp.tool_calls[idx];
            let tool_t0 = Instant::now();
            let input_preview = truncate(&tc.arguments.to_string(), 240);
            let (ok, output, official_verify_sha, verify_fail_cat, verify_executed) = if tc.name == "run_verify" {
                let rem_lock = hard_deadline.saturating_duration_since(Instant::now());
                let Ok(_vguard) = tokio::time::timeout(rem_lock, verify_gate().lock()).await else {
                    let msg = "SLA local atingido aguardando fila de verificação.";
                    messages.push(json!({"role": "tool", "tool_call_id": tc.id, "content": msg}));
                    mark_work_order_failed(&mut wo, WorkOrderFailureCategory::Infrastructure, msg);
                    stop_loop = true;
                    break;
                };
                let req_verify = wo.verify_cmd.as_deref().map(|s| s.trim()).filter(|s| !s.is_empty());
                let requested_override = tc
                    .arguments
                    .get("command")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty());
                // C2 + M21-01: NEVER allow a worker-supplied override command to substitute for `wo.verify_cmd`,
                // AND mark `verify_executed = false` so rejected override diagnostics NEVER overwrite an
                // outstanding authoritative official verification failure category (e.g. Infrastructure)!
                let is_official = match (req_verify, requested_override) {
                    (Some(_), None) => true,
                    (Some(expected), Some(ov)) if ov == expected => true,
                    _ => false,
                };
                if req_verify.is_some() && !is_official {
                    (
                        false,
                        format!(
                            "Override rejeitado: `run_verify` deve executar exatamente o `verify_cmd` configurado (`{}`). Omita `command` para executar a verificação oficial.",
                            req_verify.unwrap_or_default()
                        ),
                        None,
                        None,
                        false,
                    )
                } else if req_verify.is_none() && requested_override.is_none() {
                    // Track 1 fix: calling `run_verify({})` when no verify_cmd is configured must NOT
                    // poison `had_optional_verify_failure`! Auto-finish when all hinted files are already touched.
                    if !touched_files.is_empty() {
                        let (missing_all, missing_tests) =
                            missing_required_files(&workspace_dir, &wo.files_hint, &touched_files, "");
                        if !files_hint_is_incomplete(&wo.files_hint, &missing_all, &missing_tests) {
                            finished_summary = Some(format!(
                                "Edited {} (no verification command configured).",
                                touched_files.iter().cloned().collect::<Vec<_>>().join(", ")
                            ));
                            stop_loop = true;
                        }
                    }
                    (
                        true,
                        "No verification command configured — verification skipped. You may call `finish` now if all edits are complete.".to_string(),
                        None,
                        None,
                        false,
                    )
                } else {
                    let pre_sha = if is_official {
                        wo.worktree_path
                            .as_deref()
                            .and_then(|wt| capture_full_worktree_diff_bytes(Path::new(wt)).ok())
                            .map(|b| sha256_bytes(&b))
                    } else {
                        None
                    };
                    // H15-02: Capture pre-verification digest for in-place mode as well so mid-verify mutation is caught!
                    let pre_in_place = if is_official && wo.worktree_path.is_none() {
                        compute_touched_files_digest(&workspace_dir, &touched_files)
                    } else {
                        None
                    };
                    let ws = workspace_dir.clone();
                    let rr = effective_repo_root.clone();
                    let targs = tc.arguments.clone();
                    let vcmd = wo.verify_cmd.clone();
                    let dl = hard_deadline;
                    // H16-01 + M19-03: Pass the single absolute `hard_deadline: Instant` AND preserve
                    // typed `ShellRunOutcome` so timeout / spawn / JoinError / TOCTOU failures retain
                    // `Infrastructure` provenance through finalization instead of penalizing AIMD!
                    let shell_res = tokio::task::spawn_blocking(move || {
                        execute_run_verify_typed(&ws, &rr, &targs, vcmd.as_deref(), dl)
                    })
                    .await
                    .unwrap_or_else(|e| ShellRunOutcome {
                        ok: false,
                        output: format!("verify thread join error: {e}"),
                        timed_out: false,
                        infra_error: true,
                    });
                    let mut v_ok = shell_res.ok;
                    let mut v_out = shell_res.output;
                    let mut v_infra_fail = shell_res.timed_out || shell_res.infra_error;
                    let invented_missing_bin =
                        !is_official && !v_ok && is_command_not_found_output(&v_out);
                    if invented_missing_bin {
                        v_infra_fail = true;
                        v_out = format!(
                            "Command not installed on this machine; no official verify_cmd was configured — do not invent missing test runners. Call `finish` if your edits match the spec.\n{v_out}"
                        );
                    } else if !v_ok && !v_infra_fail {
                        if let Some(err_ctx) = extract_verify_error_context_snippet(
                            &workspace_dir,
                            Some(&effective_repo_root),
                            &v_out,
                            &wo.files_hint,
                        ) {
                            v_out.push_str(
                                "\n\n--- Context around reported error line(s) (fix the >>> line directly) ---\n",
                            );
                            v_out.push_str(&err_ctx);
                        }
                    }

                    let mut certified_sha: Option<String> = None;
                    if is_official && v_ok {
                        if let Some(wt_str) = wo.worktree_path.as_deref() {
                            match capture_full_worktree_diff_bytes(Path::new(wt_str)) {
                                Ok(post_bytes) => {
                                    let post_sha = sha256_bytes(&post_bytes);
                                    if pre_sha.as_deref() != Some(post_sha.as_str()) {
                                        // H1: Reject mid-verification mutation (pre-verify != post-verify)
                                        v_ok = false;
                                        v_infra_fail = true;
                                        v_out = format!(
                                            "TOCTOU rejeitado: a worktree mudou durante a verificação (pre != post).\n{v_out}"
                                        );
                                    } else if !post_bytes.is_empty() {
                                        certified_sha = Some(post_sha);
                                    }
                                }
                                Err(e) => {
                                    v_ok = false;
                                    v_infra_fail = true;
                                    v_out = format!("Falha ao capturar snapshot verificável da worktree: {e}\n{v_out}");
                                }
                            }
                        } else {
                            let post_in_place = compute_touched_files_digest(&workspace_dir, &touched_files);
                            if pre_in_place.is_none() || post_in_place != pre_in_place {
                                v_ok = false;
                                v_infra_fail = true;
                                v_out = format!(
                                    "TOCTOU rejeitado: os arquivos alterados in-place mudaram durante a verificação (pre != post).\n{v_out}"
                                );
                            } else {
                                certified_sha = post_in_place;
                            }
                        }
                    }
                    let fail_cat = if v_ok {
                        None
                    } else if v_infra_fail {
                        Some(WorkOrderFailureCategory::Infrastructure)
                    } else {
                        Some(WorkOrderFailureCategory::ModelQuality)
                    };
                    (
                        v_ok,
                        v_out,
                        if is_official { certified_sha } else { None },
                        fail_cat,
                        !invented_missing_bin,
                    )
                }
            } else {
                let (t_ok, t_out) = execute_worker_tool(
                    &workspace_dir,
                    &effective_repo_root,
                    &tc.name,
                    &tc.arguments,
                    wo.verify_cmd.as_deref(),
                );
                (t_ok, t_out, None, None, false)
            };

            if !ok && tc.name != "run_verify" {
                tool_errors_count += 1;
            }
            if matches!(tc.name.as_str(), "write_file" | "patch_file" | "replace_lines") && ok {
                edit_gen = edit_gen.saturating_add(1);
                // M-08: Invalidate stale optional verification state & output alongside official hashes!
                last_optional_verify_passed = None;
                optional_verify_gen = None;
                last_verify_output = None;
                last_verify_failure_category = None;
                last_verified_patch_sha = None;
                in_place_verify_digest = None;
                if let Some(p) = tc.arguments.get("path").and_then(|v| v.as_str()) {
                    #[cfg(windows)]
                    let clean = p.trim().replace('\\', "/");
                    #[cfg(not(windows))]
                    let clean = p.trim().to_string();
                    if !clean.is_empty() {
                        touched_files.insert(clean);
                    }
                }
                match tc.name.as_str() {
                    "write_file" => {
                        tool_lines_added += tc
                            .arguments
                            .get("content")
                            .and_then(|v| v.as_str())
                            .map(|s| s.lines().count() as i64)
                            .unwrap_or(0);
                    }
                    "patch_file" => {
                        tool_lines_added += tc
                            .arguments
                            .get("new_text")
                            .and_then(|v| v.as_str())
                            .map(|s| s.lines().count() as i64)
                            .unwrap_or(0);
                        tool_lines_removed += tc
                            .arguments
                            .get("old_text")
                            .and_then(|v| v.as_str())
                            .map(|s| s.lines().count() as i64)
                            .unwrap_or(0);
                    }
                    "replace_lines" => {
                        tool_lines_added += tc
                            .arguments
                            .get("new_text")
                            .and_then(|v| v.as_str())
                            .map(|s| s.lines().count() as i64)
                            .unwrap_or(0);
                        let start_line = tc
                            .arguments
                            .get("start_line")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let end_line = tc
                            .arguments
                            .get("end_line")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(start_line);
                        if end_line >= start_line && start_line > 0 {
                            tool_lines_removed += (end_line - start_line + 1) as i64;
                        }
                    }
                    _ => {}
                }
            }
            if tc.name == "run_verify" && verify_executed {
                let req_verify = wo.verify_cmd.as_deref().map(|s| s.trim()).filter(|s| !s.is_empty());
                let requested_override = tc
                    .arguments
                    .get("command")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty());
                let is_official = match (req_verify, requested_override) {
                    (Some(_), None) => true,
                    (Some(expected), Some(ov)) if ov == expected => true,
                    _ => false,
                };
                if is_official {
                    official_verify_gen = Some(edit_gen);
                    optional_verify_gen = None;
                    last_verify_passed = Some(ok);
                    last_optional_verify_passed = None;
                    if ok {
                        had_optional_verify_failure = false;
                    }
                    last_verify_output = Some(output.clone());
                    last_verify_failure_category = verify_fail_cat;
                    last_verified_patch_sha = if ok && wo.worktree_path.is_some() {
                        official_verify_sha.clone()
                    } else {
                        None
                    };
                    in_place_verify_digest = if ok && wo.worktree_path.is_none() {
                        official_verify_sha
                    } else {
                        None
                    };
                    // Cycle 15: Auto-finish immediately when official verification PASSES and all hinted files are touched!
                    if ok && !touched_files.is_empty() {
                        let (missing_all, missing_tests) =
                            missing_required_files(&workspace_dir, &wo.files_hint, &touched_files, "");
                        if !files_hint_is_incomplete(&wo.files_hint, &missing_all, &missing_tests) {
                            finished_summary = Some(format!(
                                "Edited {} and passed official verification.",
                                touched_files.iter().cloned().collect::<Vec<_>>().join(", ")
                            ));
                            stop_loop = true;
                        }
                    }
                } else {
                    // M15-04 + M19-03 + M21-01 + M-08 + C2-M06: Track executed optional verification at current
                    // edit_gen AND retain `had_optional_verify_failure` until a fresh verify actually PASSES!
                    optional_verify_gen = Some(edit_gen);
                    last_optional_verify_passed = Some(ok);
                    last_verify_output = Some(output.clone());
                    if !ok {
                        if verify_fail_cat != Some(WorkOrderFailureCategory::Infrastructure) {
                            had_optional_verify_failure = true;
                        }
                        if last_verify_passed.is_none() {
                            last_verify_failure_category = verify_fail_cat;
                        }
                        last_verified_patch_sha = None;
                        in_place_verify_digest = None;
                    } else {
                        had_optional_verify_failure = false;
                        if last_verify_passed.is_none() {
                            last_verify_failure_category = None;
                        }
                    }
                }
            }
            if tc.name == "finish" {
                let (missing_all, missing_tests) =
                    missing_required_files(&workspace_dir, &wo.files_hint, &touched_files, "");
                // M15-05: Use ONE unified completeness predicate across mid-loop and final gates!
                let incomplete_on_finish =
                    files_hint_is_incomplete(&wo.files_hint, &missing_all, &missing_tests);
                let rem_secs = hard_deadline.saturating_duration_since(Instant::now()).as_secs();
                if incomplete_on_finish && nudged_completeness_count < 2 && step < wo.max_steps && rem_secs >= 20 {
                    nudged_completeness_count += 1;
                    let warn = format!(
                        "FINISH REJECTED (Completeness Gate): Required files from `files_hint` have NOT been created/edited yet: {}. Do NOT stop early — edit/create these files now, run `run_verify`, and only then call `finish`.",
                        missing_all.join(", ")
                    );
                    let _ = db.add_work_order_step(
                        &wo.id,
                        step,
                        "guard",
                        Some("completeness_gate"),
                        "Blocked premature finish",
                        &warn,
                        0,
                    );
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": tc.id,
                        "content": warn
                    }));
                    continue;
                }
                // Unverified Edits Gate (`C2-M06`): if the worker edited files after an official verify
                // OR after a failing optional verify without re-verifying, require `run_verify` NOW!
                let edited_since_official = edit_gen > 0 && official_verify_gen != Some(edit_gen);
                let unverified_after_opt_fail =
                    had_optional_verify_failure && optional_verify_gen != Some(edit_gen);
                if ((edited_since_official && wo.verify_cmd.is_some()) || unverified_after_opt_fail)
                    && nudged_verify_repair_count < 2
                    && step < wo.max_steps
                    && rem_secs >= 20
                {
                    nudged_verify_repair_count += 1;
                    let warn = format!(
                        "FINISH REJECTED (Unverified Edits — attempt {}/2, {} steps left): You have unverified edits — call `run_verify` NOW to confirm your latest changes before calling `finish`.",
                        nudged_verify_repair_count,
                        wo.max_steps.saturating_sub(step)
                    );
                    let _ = db.add_work_order_step(
                        &wo.id,
                        step,
                        "guard",
                        Some("unverified_edits_gate"),
                        "Required run_verify after latest edits",
                        &warn,
                        0,
                    );
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": tc.id,
                        "content": warn
                    }));
                    continue;
                }
                // Cycle 15 + M-08 Self-Repair Gate: Reject premature finish while verification is failing
                // for the CURRENT edit generation (official OR optional on `verify_cmd = None` jobs!)
                let verify_failed = verify_failure_is_fresh(
                    edit_gen,
                    official_verify_gen,
                    last_verify_passed,
                    optional_verify_gen,
                    last_optional_verify_passed,
                );
                if verify_failed
                    && nudged_verify_repair_count < 2
                    && step < wo.max_steps
                    && rem_secs >= 20
                {
                    nudged_verify_repair_count += 1;
                    let err_tail = last_verify_output
                        .as_deref()
                        .map(|o| truncate(o.trim(), 700))
                        .unwrap_or_else(|| "Verification exited non-zero.".to_string());
                    let missing_note = if missing_all.is_empty() {
                        String::new()
                    } else {
                        format!(" Note: these target files were not modified yet: {}.", missing_all.join(", "))
                    };
                    let warn = format!(
                        "FINISH REJECTED (Self-Repair Gate — attempt {}/2, {} steps left): Verification FAILED. Do NOT give up yet! Fix the error below using `replace_lines`/`patch_file`/`write_file`, then call `run_verify` until exit=0.{missing_note}\n\nLast verify output:\n{err_tail}",
                        nudged_verify_repair_count,
                        wo.max_steps.saturating_sub(step)
                    );
                    let _ = db.add_work_order_step(
                        &wo.id,
                        step,
                        "guard",
                        Some("self_repair_gate"),
                        "Rejected give-up after verify failure",
                        &truncate(&warn, 500),
                        0,
                    );
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": tc.id,
                        "content": warn
                    }));
                    continue;
                }
                finished_summary = tc
                    .arguments
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .map(sanitize_worker_summary)
                    .or_else(|| Some(sanitize_worker_summary(&output)));
                stop_loop = true;
            }

            let tool_ms = tool_t0.elapsed().as_millis() as i64;
            let _ = db.add_work_order_step(
                &wo.id,
                step,
                "tool",
                Some(&tc.name),
                &input_preview,
                &truncate(&output, 600),
                tool_ms,
            );
            append_run_trace_event(
                &wo.id,
                json!({
                    "event": if tc.name == "run_verify" { "verify" } else { "tool_call" },
                    "ts": Utc::now().to_rfc3339(),
                    "step": step,
                    "tool": tc.name,
                    "duration_ms": tool_ms,
                    "input": truncate(&input_preview, 400),
                    "output": truncate(&output, 800),
                }),
            );

            messages.push(json!({
                "role": "tool",
                "tool_call_id": tc.id,
                "content": truncate(&output, 14000)
            }));
        }

        db.update_work_order(&wo)?;
        emit(
            &tx,
            "work_order_step",
            json!({"id": wo.id, "step": step, "tokens": wo.local_tokens_in + wo.local_tokens_out}),
        );

        if stop_loop {
            break;
        }

        // Anti-wander nudge: if local model spends 5+ steps inspecting without editing any target file,
        // steer it firmly back to calling patch_file / write_file on files_hint.
        if !nudged_to_edit
            && !wo.files_hint.is_empty()
            && touched_files.is_empty()
            && step >= 4
            && step + 2 < wo.max_steps
        {
            nudged_to_edit = true;
            messages.push(json!({
                "role": "user",
                "content": format!(
                    "FOCUS CHECK: You have spent {step} steps reading/searching without editing any file yet. Stop exploring unrelated files and immediately call `replace_lines`, `patch_file`, or `write_file` on the target file(s) ({}), then call `run_verify` and `finish`.",
                    wo.files_hint.join(", ")
                )
            }));
        }
    }

    // If the step limit was reached without calling `finish`, request one concise wrap-up summary (only if SLA permits!)
    let rem_for_wrap = hard_deadline.saturating_duration_since(Instant::now());
    if finished_summary.is_none() && wo.error.is_none() && rem_for_wrap.as_secs() >= 6 {
        messages.push(json!({
            "role": "user",
            "content": "You reached the step limit. Do not call any tools. Provide a concise 2-4 sentence summary of what you inspected, changed, and verified."
        }));
        if let Ok(Ok(wrap)) = tokio::time::timeout(
            rem_for_wrap.min(Duration::from_secs(15)),
            engine.chat_for_coder_lane(&coder_engine_cfg, pin_coder_lane, &messages, None, 0.15, 512),
        )
        .await
        {
            wo.local_tokens_in += wrap.prompt_tokens;
            wo.local_tokens_out += wrap.completion_tokens;
            let cleaned = strip_tool_call_xml(wrap.content.trim());
            if !cleaned.is_empty() {
                finished_summary = Some(cleaned);
            }
        }
    }

    // Final verification gate if verify_cmd exists and edits happened since last official run
    // H15-01 + H15-02: Bound BOTH the lock wait and verify execution by `hard_deadline`, and certify pre==post in BOTH worktree & in-place modes!
    if wo.error.is_none() {
        if let Some(vcmd) = wo.verify_cmd.as_deref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
            let edited_since_official = edit_gen > 0 && official_verify_gen != Some(edit_gen);
            if last_verify_passed.is_none() || edited_since_official {
                let rem_lock = hard_deadline.saturating_duration_since(Instant::now());
                if rem_lock.is_zero() {
                    let msg = "SLA local atingido antes da verificação final.".to_string();
                    last_verify_passed = Some(false);
                    last_verify_output = Some(msg.clone());
                    last_verified_patch_sha = None;
                    in_place_verify_digest = None;
                    mark_work_order_failed(&mut wo, WorkOrderFailureCategory::Infrastructure, msg);
                } else if let Ok(_vguard) = tokio::time::timeout(rem_lock, verify_gate().lock()).await {
                    let pre_sha = wo
                        .worktree_path
                        .as_deref()
                        .and_then(|wt| capture_full_worktree_diff_bytes(Path::new(wt)).ok())
                        .map(|b| sha256_bytes(&b));
                    let pre_in_place = if wo.worktree_path.is_none() {
                        compute_touched_files_digest(&workspace_dir, &touched_files)
                    } else {
                        None
                    };
                    let vt0 = Instant::now();
                    let ws_f = workspace_dir.clone();
                    let rr_f = effective_repo_root.clone();
                    let vcmd_owned = vcmd.to_string();
                    let dl_f = hard_deadline;
                    let shell_res = tokio::task::spawn_blocking(move || {
                        run_shell_in_dir_with_deadline_typed(&ws_f, Some(&rr_f), &vcmd_owned, dl_f)
                    })
                    .await
                    .unwrap_or_else(|e| ShellRunOutcome {
                        ok: false,
                        output: format!("final verify join error: {e}"),
                        timed_out: false,
                        infra_error: true,
                    });
                    let mut ok = shell_res.ok;
                    let mut out = shell_res.output;
                    let mut verify_infra_fail = shell_res.timed_out || shell_res.infra_error;
                    let mut certified_sha: Option<String> = None;
                    let mut certified_in_place: Option<String> = None;
                    if ok {
                        if let Some(wt_str) = wo.worktree_path.as_deref() {
                            match capture_full_worktree_diff_bytes(Path::new(wt_str)) {
                                Ok(post_bytes) => {
                                    let post_sha = sha256_bytes(&post_bytes);
                                    if pre_sha.as_deref() != Some(post_sha.as_str()) {
                                        ok = false;
                                        verify_infra_fail = true;
                                        out = format!(
                                            "TOCTOU rejeitado: a worktree mudou durante a verificação final (pre != post).\n{out}"
                                        );
                                    } else if !post_bytes.is_empty() {
                                        certified_sha = Some(post_sha);
                                    }
                                }
                                Err(e) => {
                                    ok = false;
                                    verify_infra_fail = true;
                                    out = format!("Falha ao capturar snapshot verificável da worktree: {e}\n{out}");
                                }
                            }
                        } else {
                            let post_in_place = compute_touched_files_digest(&workspace_dir, &touched_files);
                            if pre_in_place.is_none() || post_in_place != pre_in_place {
                                ok = false;
                                verify_infra_fail = true;
                                out = format!(
                                    "TOCTOU rejeitado: os arquivos in-place mudaram durante a verificação final (pre != post).\n{out}"
                                );
                            } else {
                                certified_in_place = post_in_place;
                            }
                        }
                    }
                    if !ok && verify_infra_fail {
                        wo.failure_category = Some(WorkOrderFailureCategory::Infrastructure);
                    }
                    last_verify_passed = Some(ok);
                    last_verify_output = Some(out.clone());
                    last_verified_patch_sha = if ok { certified_sha } else { None };
                    in_place_verify_digest = if ok { certified_in_place } else { None };
                    let verify_ms = vt0.elapsed().as_millis() as i64;
                    let _ = db.add_work_order_step(
                        &wo.id,
                        wo.steps_taken + 1,
                        "verifier",
                        Some("final_verify"),
                        vcmd,
                        &truncate(&out, 800),
                        verify_ms,
                    );
                    append_run_trace_event(
                        &wo.id,
                        json!({
                            "event": "verify",
                            "ts": Utc::now().to_rfc3339(),
                            "step": wo.steps_taken + 1,
                            "cmd": vcmd,
                            "passed": ok,
                            "duration_ms": verify_ms,
                            "output": truncate(&out, 1200),
                        }),
                    );
                } else {
                    let msg = "SLA local atingido aguardando fila da verificação final.".to_string();
                    last_verify_passed = Some(false);
                    last_verify_output = Some(msg.clone());
                    last_verified_patch_sha = None;
                    in_place_verify_digest = None;
                    mark_work_order_failed(&mut wo, WorkOrderFailureCategory::Infrastructure, msg);
                }
            }
        }
    }

    // M15-04 + C2-M06: Official `last_verify_passed` is authoritative; a failed optional verify
    // (even if followed by an unverified edit!) blocks clean success until a fresh verify passes!
    wo.verify_passed = resolve_final_verify_passed(
        last_verify_passed,
        last_optional_verify_passed,
        had_optional_verify_failure,
    );
    wo.verify_output = last_verify_output;

    if is_git {
        if let Some(ref wt_str) = wo.worktree_path {
            match capture_git_diff(Path::new(wt_str)) {
                Ok(d) => wo.git_diff = Some(d),
                Err(e) => {
                    wo.git_diff = None;
                    if wo.error.is_none() {
                        mark_work_order_failed(
                            &mut wo,
                            WorkOrderFailureCategory::Infrastructure,
                            format!("Falha ao capturar git diff da worktree: {e}"),
                        );
                        wo.verify_passed = Some(false);
                    }
                }
            }
        } else {
            // In-place run: never run `git add -N .` or leak unrelated dirty repo changes;
            // H1: propagate capture failures so uncaptured patches NEVER earn `succeeded`!
            match capture_scoped_in_place_diff(&workspace_dir, &touched_files) {
                Ok(d) => wo.git_diff = Some(d),
                Err(e) => {
                    wo.git_diff = None;
                    if wo.error.is_none() {
                        mark_work_order_failed(
                            &mut wo,
                            WorkOrderFailureCategory::Infrastructure,
                            format!("Falha ao capturar git diff escopado in-place: {e}"),
                        );
                        wo.verify_passed = Some(false);
                    }
                }
            }
        }
    }

    let step_savings =
        wo.steps_taken.max(1) * (cfg.routing.estimated_frontier_tokens_per_step as i64);
    let est_workload_tokens = step_savings + (wo.local_tokens_in + wo.local_tokens_out) / 2;

    if wo.error.is_none() {
        let diff_str = wo.git_diff.as_deref().unwrap_or("");
        let diff_empty = diff_str.trim().is_empty();
        let expected_edits = !wo.files_hint.is_empty();
        let (missing_all, missing_tests) =
            missing_required_files(&workspace_dir, &wo.files_hint, &touched_files, diff_str);
        // M15-05: Identical completeness predicate to the mid-loop finish gate!
        let severe_incomplete =
            files_hint_is_incomplete(&wo.files_hint, &missing_all, &missing_tests);

        if expected_edits && touched_files.is_empty() && diff_empty {
            wo.status = "failed".to_string();
            wo.failure_category.get_or_insert(
                last_verify_failure_category.unwrap_or(WorkOrderFailureCategory::ModelQuality),
            );
            wo.error = Some(
                "Worker local encerrou sem alterar nenhum arquivo (git_diff vazio).".to_string(),
            );
            wo.summary = finished_summary.or_else(|| wo.error.clone());
            // Clean up untouched temporary worktree so ~/.equinox/worktrees never accumulates empty branches
            if let Some(wt_str) = wo.worktree_path.take() {
                cleanup_git_worktree(git_root.as_deref().unwrap_or(&repo), Path::new(&wt_str), wo.branch_name.as_deref());
                wo.branch_name = None;
            }
        } else if severe_incomplete {
            wo.status = "failed".to_string();
            wo.failure_category.get_or_insert(
                last_verify_failure_category.unwrap_or(WorkOrderFailureCategory::ModelQuality),
            );
            wo.error = Some(format!(
                "Conclusão parcial bloqueada (Completeness Gate): {} de {} arquivos obrigatórios não foram criados/alterados ({}).",
                missing_all.len(),
                wo.files_hint.len(),
                missing_all.join(", ")
            ));
            wo.summary = Some(format!(
                "{} | {}",
                wo.error.as_deref().unwrap_or(""),
                finished_summary.unwrap_or_default()
            ));
        } else {
            // Fast 35ms auto syntax gate for plain JS/MJS/CJS files when caller omitted verify_cmd
            if wo.verify_passed.is_none() && crate::arena_verifier::node_available() {
                for tf in &touched_files {
                    let low = tf.to_ascii_lowercase();
                    if low.ends_with(".js") || low.ends_with(".mjs") || low.ends_with(".cjs") {
                        let abs = workspace_dir.join(tf);
                        if abs.is_file() {
                            if let Ok(out) = Command::new("node")
                                .args(["--check", &abs.to_string_lossy()])
                                .output()
                            {
                                if !out.status.success() {
                                    let err_txt = String::from_utf8_lossy(&out.stderr);
                                    wo.verify_passed = Some(false);
                                    wo.verify_output = Some(format!(
                                        "Auto syntax gate (`node --check {tf}`) falhou:\n{}",
                                        err_txt.chars().take(400).collect::<String>()
                                    ));
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            let passed = wo.verify_passed.unwrap_or(true);
            wo.status = if passed {
                "succeeded".to_string()
            } else {
                wo.failure_category.get_or_insert(
                    last_verify_failure_category.unwrap_or(WorkOrderFailureCategory::ModelQuality),
                );
                if wo.error.is_none() {
                    wo.error = Some(format!(
                        "Verification failed: {}",
                        summarize_verify_error_line(wo.verify_output.as_deref())
                    ));
                }
                "failed".to_string()
            };
            wo.summary = finished_summary.or_else(|| {
                Some(if passed {
                    "Local worker completed work order.".to_string()
                } else {
                    "Local worker finished steps, but verification failed.".to_string()
                })
            });
        }
    }

    // R7 (P0-2): Run automatic syntax verification BEFORE H15-02 SHA-256 patch certification so
    // auto-verified worktrees and in-place runs receive a valid `verified_patch_sha256` certificate!
    let auto_syntax_ran = wo.status == "succeeded"
        && wo
            .verify_cmd
            .as_deref()
            .map(|s| s.trim().is_empty())
            .unwrap_or(true)
        && wo.verify_passed.is_none()
        && !had_optional_verify_failure
        && !touched_files.is_empty();
    if auto_syntax_ran {
        let pre_wt_sha = wo
            .worktree_path
            .as_deref()
            .and_then(|wt| capture_full_worktree_diff_bytes(Path::new(wt)).ok())
            .filter(|b| !b.is_empty())
            .map(|b| sha256_bytes(&b));
        let pre_inplace_sha = if wo.worktree_path.is_none() {
            compute_touched_files_digest(&workspace_dir, &touched_files)
        } else {
            None
        };
        if let Some((syn_ok, syn_msg)) = run_auto_syntax_verify(&workspace_dir, &touched_files) {
            if syn_ok {
                wo.verify_passed = Some(true);
                wo.verify_output = Some(syn_msg);
                if let Some(ref wt_str) = wo.worktree_path {
                    let post_bytes_opt = capture_full_worktree_diff_bytes(Path::new(wt_str))
                        .ok()
                        .filter(|b| !b.is_empty());
                    let post_wt_sha = post_bytes_opt.as_ref().map(|b| sha256_bytes(b));
                    // R12 (P0/P1): Verify scope directly on the EXACT `post_bytes` buffer hashed into
                    // `last_verified_patch_sha` (zero TOCTOU gap vs a separate `git status` call).
                    // Use strict UTF-8 (fail closed on non-UTF-8), normalize `\` -> `/` ONLY on Windows,
                    // reject quoted paths and rename/copy headers, and require symmetric `a/<p> b/<p>` in scope.
                    let all_paths_in_scope = {
                        let wt_path = Path::new(wt_str);
                        let norm_path = |raw: &str| -> String {
                            #[cfg(windows)]
                            {
                                raw.replace('\\', "/")
                            }
                            #[cfg(not(windows))]
                            {
                                raw.to_string()
                            }
                        };
                        let rel_prefix = workspace_dir
                            .strip_prefix(wt_path)
                            .ok()
                            .map(|p| {
                                norm_path(&p.to_string_lossy())
                                    .trim_matches('/')
                                    .to_string()
                            })
                            .filter(|s| !s.is_empty());
                        let norm_touched: HashSet<String> = touched_files
                            .iter()
                            .map(|p| {
                                let cleaned = norm_path(p).trim_start_matches("./").to_string();
                                match rel_prefix.as_deref() {
                                    Some(pref) if !cleaned.starts_with(&format!("{pref}/")) => {
                                        format!("{pref}/{cleaned}")
                                    }
                                    _ => cleaned,
                                }
                            })
                            .collect();
                        post_bytes_opt.as_deref().is_some_and(|bytes| {
                            let mut saw_any = false;
                            for raw_line in bytes.split(|b| *b == b'\n') {
                                let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
                                if line.starts_with(b"rename from ")
                                    || line.starts_with(b"rename to ")
                                    || line.starts_with(b"copy from ")
                                    || line.starts_with(b"copy to ")
                                    || line.starts_with(b"Submodule ")
                                    || (line.starts_with(b"diff --") && !line.starts_with(b"diff --git "))
                                {
                                    return false;
                                }
                                if let Some(rest_b) = line.strip_prefix(b"diff --git ") {
                                    let Ok(rest) = std::str::from_utf8(rest_b) else {
                                        return false;
                                    };
                                    if rest.starts_with('"') || rest.contains('"') {
                                        return false;
                                    }
                                    // Exact symmetric match: "a/<p> b/<p>" -> odd byte len with ' ' at midpoint.
                                    let rb = rest.as_bytes();
                                    if rb.len() < 5 || rb.len() % 2 == 0 {
                                        return false;
                                    }
                                    let mid = rb.len() / 2;
                                    if rb[mid] != b' ' {
                                        return false;
                                    }
                                    let Some(p_left) = rest[..mid].strip_prefix("a/") else {
                                        return false;
                                    };
                                    let Some(p_right) = rest[mid + 1..].strip_prefix("b/") else {
                                        return false;
                                    };
                                    if p_left.is_empty() || p_left != p_right {
                                        return false;
                                    }
                                    saw_any = true;
                                    if !norm_touched.contains(p_left) {
                                        return false;
                                    }
                                }
                            }
                            saw_any
                        })
                    };
                    if pre_wt_sha.is_some() && pre_wt_sha == post_wt_sha && all_paths_in_scope {
                        if let Some(ref bytes) = post_bytes_opt {
                            let full_txt = String::from_utf8_lossy(bytes);
                            let preview = if full_txt.chars().count() > 32_000 {
                                format!(
                                    "{}\n…[truncated]",
                                    full_txt.chars().take(32_000).collect::<String>()
                                )
                            } else {
                                full_txt.into_owned()
                            };
                            wo.git_diff = Some(preview);
                        }
                        last_verified_patch_sha = post_wt_sha;
                    }
                } else {
                    let post_inplace_sha =
                        compute_touched_files_digest(&workspace_dir, &touched_files);
                    if pre_inplace_sha.is_some() && pre_inplace_sha == post_inplace_sha {
                        in_place_verify_digest = post_inplace_sha;
                    }
                }
            } else {
                wo.verify_passed = Some(false);
                wo.status = "failed".to_string();
                wo.failure_category = Some(WorkOrderFailureCategory::ModelQuality);
                wo.verify_output = Some(syn_msg.clone());
                wo.error = Some(syn_msg);
            }
        }
    }

    // H15-02: Confirm final live state STILL matches the exact pre==post SHA-256 captured DURING verification
    // for BOTH worktree AND in-place execution modes (zero post-verify TOCTOU!).
    if wo.status == "succeeded" && wo.verify_passed == Some(true) {
        if let Some(ref wt_str) = wo.worktree_path {
            match (last_verified_patch_sha.as_deref(), capture_full_worktree_diff_bytes(Path::new(wt_str))) {
                (Some(certified), Ok(live_bytes)) if !live_bytes.is_empty() && sha256_bytes(&live_bytes) == certified => {
                    wo.verified_patch_sha256 = Some(certified.to_string());
                }
                (Some(_), Ok(_)) => {
                    wo.status = "failed".to_string();
                    wo.failure_category = Some(WorkOrderFailureCategory::Infrastructure);
                    wo.verify_passed = Some(false);
                    wo.verified_patch_sha256 = None;
                    wo.error = Some(
                        "TOCTOU bloqueado: o diff na worktree mudou entre a verificação e o fechamento do Work Order."
                            .to_string(),
                    );
                }
                (_, Err(e)) => {
                    wo.status = "failed".to_string();
                    wo.failure_category = Some(WorkOrderFailureCategory::Infrastructure);
                    wo.verify_passed = Some(false);
                    wo.verified_patch_sha256 = None;
                    wo.error = Some(format!(
                        "Falha ao certificar snapshot final da worktree ({e}) — re-verifique antes de aplicar."
                    ));
                }
                (None, Ok(_)) => {
                    wo.status = "failed".to_string();
                    wo.failure_category = Some(WorkOrderFailureCategory::Infrastructure);
                    wo.verify_passed = Some(false);
                    wo.verified_patch_sha256 = None;
                    wo.error = Some(
                        "Work Order sem certificado SHA-256 de verificação — re-verifique antes de aplicar."
                            .to_string(),
                    );
                }
            }
        } else if wo.verify_cmd.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false)
            || auto_syntax_ran
        {
            let live_digest = compute_touched_files_digest(&workspace_dir, &touched_files);
            match (in_place_verify_digest.as_deref(), live_digest.as_deref()) {
                (Some(certified), Some(live)) if certified == live => {
                    wo.verified_patch_sha256 = Some(certified.to_string());
                }
                (Some(_), _) => {
                    wo.status = "failed".to_string();
                    wo.failure_category = Some(WorkOrderFailureCategory::Infrastructure);
                    wo.verify_passed = Some(false);
                    wo.verified_patch_sha256 = None;
                    wo.error = Some(
                        "TOCTOU bloqueado: arquivos alterados in-place mudaram entre a verificação e o fechamento do Work Order."
                            .to_string(),
                    );
                }
                (None, _) => {
                    wo.status = "failed".to_string();
                    wo.failure_category = Some(WorkOrderFailureCategory::Infrastructure);
                    wo.verify_passed = Some(false);
                    wo.verified_patch_sha256 = None;
                    wo.error = Some(
                        "Work Order in-place sem certificado de verificação — re-verifique antes de considerar concluído."
                            .to_string(),
                    );
                }
            }
        }
    }
    if let Some(ref s) = wo.summary {
        wo.summary = Some(sanitize_worker_summary(s));
    }

    // Authoritative realized-savings policy: ONLY positively verified (`verify_passed == Some(true)`) succeeded orders earn realized savings!
    wo.frontier_tokens_saved =
        crate::db::realized_work_order_tokens_saved(&wo.status, wo.verify_passed, est_workload_tokens);

    let (mut added, mut removed) = count_diff_lines(wo.git_diff.as_deref().unwrap_or(""));
    if added == 0 && removed == 0 && (tool_lines_added > 0 || tool_lines_removed > 0) {
        added = tool_lines_added;
        removed = tool_lines_removed;
    }
    wo.diff_lines_added = added;
    wo.diff_lines_removed = removed;
    wo.tool_errors = tool_errors_count;
    wo.duration_ms = wo_started_at.elapsed().as_millis() as i64;
    wo.quality_score = compute_work_order_quality_score(
        &wo.status,
        wo.verify_passed,
        wo.diff_lines_added + wo.diff_lines_removed,
        wo.steps_taken,
        wo.max_steps,
        wo.tool_errors,
        !wo.files_hint.is_empty(),
    );

    // R7 (P0-3): Guarantee every finished Work Order carries a terminal status.
    if wo.status == "running" || wo.status == "queued" {
        let msg = wo
            .error
            .clone()
            .unwrap_or_else(|| "Work Order encerrou em estado não-terminal.".to_string());
        mark_work_order_failed(&mut wo, WorkOrderFailureCategory::Infrastructure, msg);
    }
    wo.finished_at = Some(Utc::now().to_rfc3339());
    append_run_trace_event(
        &wo.id,
        json!({
            "event": "run_end",
            "ts": wo.finished_at,
            "status": wo.status,
            "failure_category": wo.failure_category,
            "verify_passed": wo.verify_passed,
            "steps_taken": wo.steps_taken,
            "duration_ms": wo_started_at.elapsed().as_millis() as i64,
            "local_tokens_in": wo.local_tokens_in,
            "local_tokens_out": wo.local_tokens_out,
            "diff_lines_added": wo.diff_lines_added,
            "diff_lines_removed": wo.diff_lines_removed,
            "error": wo.error,
        }),
    );
    db.update_work_order(&wo)?;
    crate::adaptive::record_work_order_outcome(&db, &cfg, &wo);

    // Auto-escalate if configured and local execution failed
    // M21-06: On escalation failure, reload the authoritative persisted WorkOrder from SQLite
    // (which holds the updated escalation failure category, error, and timestamps) so callers,
    // MCP `wait=true`, handoffs, events, and notifications NEVER return stale pre-escalation state!
    if wo.status == "failed" && cfg.routing.auto_escalate_on_fail {
        if let Some(target) = wo.escalate_to.clone() {
            match escalate_work_order(&db, &cfg, &tx, &wo.id, &target).await {
                Ok(esc) => return Ok(esc),
                Err(esc_err) => {
                    if let Ok(Some(reloaded)) = db.get_work_order(&wo.id) {
                        wo = reloaded;
                    } else {
                        mark_work_order_failed(
                            &mut wo,
                            WorkOrderFailureCategory::Infrastructure,
                            format!("Auto-escalation to {target} failed: {esc_err}"),
                        );
                    }
                }
            }
        }
    }

    // Record handoff into Shared Brain + Transit Event
    // M22-01: Always surface authoritative failure error ahead of any stale prior summary!
    let outcome_text = authoritative_work_order_outcome(&wo);
    let _ = db.insert_memory(NewMemory {
        kind: "handoff".into(),
        scope: scope.to_string(),
        title: format!("Work Order {}: {}", wo.status, wo.title),
        content: format!(
            "Requested by {}. Engine: {}. Steps: {}. Branch: {}. Verify: {:?}. Outcome: {}",
            wo.requested_by,
            wo.assigned_engine,
            wo.steps_taken,
            wo.branch_name.as_deref().unwrap_or("in-place"),
            wo.verify_passed,
            outcome_text
        ),
        source_provider: wo.assigned_engine.clone(),
        tags: vec!["work-order".into(), wo.status.clone()],
        pinned: false,
    });
    let _ = db.log_event_with_wo(
        "offload",
        &wo.assigned_engine,
        &format!("Work Order {} ({})", wo.title, wo.status),
        &outcome_text,
        wo.local_tokens_in + wo.local_tokens_out,
        wo.frontier_tokens_saved,
        Some(&wo.id),
    );

    notify::send_desktop_notification(
        &format!("Equinox — Tarefa {}: {}", wo.status, wo.title),
        &outcome_text,
    );

    emit(&tx, "work_order_updated", json!({"id": wo.id, "status": wo.status}));
    crate::telemetry::invalidate_metrics_cache();
    Ok(wo)
}

/// Hybrid Architecture Peer Subscription Worker: delegates complex multi-file coding specs
/// directly to a sibling paid subscription CLI (`codex`, `gemini`, or `claude`) inside the repo/worktree.
async fn execute_peer_work_order(
    db: Db,
    cfg: EquinoxConfig,
    tx: broadcast::Sender<String>,
    mut wo: WorkOrder,
) -> Result<WorkOrder> {
    let t0 = Instant::now();
    let provider = wo.assigned_engine.clone();
    wo.status = "running".to_string();
    wo.started_at = Some(Utc::now().to_rfc3339());
    db.update_work_order(&wo)?;
    emit(&tx, "work_order_updated", json!({"id": wo.id, "status": "running"}));

    let repo = PathBuf::from(&wo.repo_path);
    if !repo.exists() {
        let missing_msg = format!("Repository path does not exist: {}", wo.repo_path);
        mark_work_order_failed(&mut wo, WorkOrderFailureCategory::Infrastructure, missing_msg);
        wo.finished_at = Some(Utc::now().to_rfc3339());
        db.update_work_order(&wo)?;
        return Ok(wo);
    }

    // H19-01: Fallible Git discovery distinguishes confirmed non-Git dirs from operational Git
    // failures BEFORE peer execution or certification!
    let git_root = match detect_git_toplevel(&repo) {
        Ok(GitRepoState::GitRoot(root)) => Some(root),
        Ok(GitRepoState::NotAGitRepo) => None,
        Err(e) => {
            wo.verify_passed = Some(false);
            mark_work_order_failed(
                &mut wo,
                WorkOrderFailureCategory::Infrastructure,
                format!("Falha ao determinar estado Git para Peer Work Order (abortado): {e}"),
            );
            wo.finished_at = Some(Utc::now().to_rfc3339());
            db.update_work_order(&wo)?;
            emit(&tx, "work_order_updated", json!({"id": wo.id, "status": "failed"}));
            return Ok(wo);
        }
    };
    let is_git = git_root.is_some();
    let repo_subpath = git_root
        .as_ref()
        .and_then(|root| {
            let c_root = std::fs::canonicalize(root).ok()?;
            let c_repo = std::fs::canonicalize(&repo).ok()?;
            c_repo.strip_prefix(&c_root).ok().map(PathBuf::from)
        })
        .unwrap_or_default();
    let workspace_dir = if wo.use_worktree {
        let Some(ref root) = git_root else {
            wo.verify_passed = Some(false);
            mark_work_order_failed(
                &mut wo,
                WorkOrderFailureCategory::Infrastructure,
                format!(
                    "Peer Work Order solicitou isolamento em worktree, mas `{}` não é um repositório Git válido.",
                    repo.display()
                ),
            );
            wo.finished_at = Some(Utc::now().to_rfc3339());
            db.update_work_order(&wo)?;
            emit(&tx, "work_order_updated", json!({"id": wo.id, "status": "failed"}));
            return Ok(wo);
        };
        match create_git_worktree(root, &wo.id) {
            Ok((wt_path, branch)) => {
                wo.worktree_path = Some(wt_path.to_string_lossy().to_string());
                wo.branch_name = Some(branch);
                db.update_work_order(&wo)?;
                let candidate = if repo_subpath.as_os_str().is_empty() {
                    wt_path.clone()
                } else {
                    wt_path.join(&repo_subpath)
                };
                match validate_isolated_workspace(&wt_path, &candidate) {
                    Ok(canon_ws) => canon_ws,
                    Err(e) => {
                        wo.verify_passed = Some(false);
                        mark_work_order_failed(
                            &mut wo,
                            WorkOrderFailureCategory::Infrastructure,
                            format!(
                                "Subdiretório isolado indisponível na worktree do Peer Work Order (abortado para proteger o repositório principal): {e}"
                            ),
                        );
                        wo.finished_at = Some(Utc::now().to_rfc3339());
                        db.update_work_order(&wo)?;
                        emit(&tx, "work_order_updated", json!({"id": wo.id, "status": "failed"}));
                        return Ok(wo);
                    }
                }
            }
            Err(e) => {
                wo.verify_passed = Some(false);
                mark_work_order_failed(
                    &mut wo,
                    WorkOrderFailureCategory::Infrastructure,
                    format!(
                        "Falha ao isolar worktree do Peer Work Order (abortado para proteger o repositório principal): {e}"
                    ),
                );
                wo.finished_at = Some(Utc::now().to_rfc3339());
                db.update_work_order(&wo)?;
                emit(&tx, "work_order_updated", json!({"id": wo.id, "status": "failed"}));
                return Ok(wo);
            }
        }
    } else {
        repo.clone()
    };
    let effective_repo_root = wo
        .worktree_path
        .as_ref()
        .map(PathBuf::from)
        .or_else(|| git_root.clone())
        .unwrap_or_else(|| workspace_dir.clone());
    let prompt = format!(
        "You are executing an Equinox Peer Work Order delegated by `{}`.\n\n## Title\n{}\n\n## Target Files\n{}\n\n## Specification\n{}\n\n## Verification Command\n{}\n\nApply all required edits directly inside the current directory, verify them, and finish with a concise summary.",
        wo.requested_by,
        wo.title,
        if wo.files_hint.is_empty() { "See spec".into() } else { wo.files_hint.join(", ") },
        wo.spec,
        wo.verify_cmd.as_deref().unwrap_or("None")
    );

    let cwd_str = workspace_dir.to_string_lossy().to_string();
    match providers::run_subscription_cli(&cfg, &provider, &prompt, Some(&cwd_str)).await {
        Ok(answer) => {
            wo.steps_taken = 1;
            wo.summary = Some(truncate(&answer, 2000));
            let _ = db.add_work_order_step(
                &wo.id,
                1,
                "peer",
                Some(&provider),
                "Peer subscription execution",
                &truncate(&answer, 800),
                t0.elapsed().as_millis() as i64,
            );
            let mut peer_verified_patch_sha: Option<String> = None;
            let mut peer_in_place_cert: Option<PeerInPlaceCertSnapshot> = None;
            // H16-02 + H17-02: Normalize peer in-place certification against `effective_repo_root` when
            // inside Git (handling subdirectory `repo_subpath` cleanly!) and reconcile `files_hint` WITH
            // full NUL-delimited Git dirty discovery (ZERO silent truncation; fail-closed on errors!).
            let peer_cert_root: &Path = if is_git { &effective_repo_root } else { &workspace_dir };
            let peer_hints_norm: Vec<String> = wo
                .files_hint
                .iter()
                .filter_map(|h| {
                    let clean = h.trim().replace('\\', "/").trim_start_matches("./").to_string();
                    if clean.is_empty() {
                        return None;
                    }
                    if is_git && !repo_subpath.as_os_str().is_empty() {
                        let sub = repo_subpath.to_string_lossy().replace('\\', "/");
                        let sub_trim = sub.trim_matches('/');
                        if clean.starts_with(&format!("{sub_trim}/")) || Path::new(&clean).is_absolute() {
                            Some(clean)
                        } else {
                            Some(format!("{sub_trim}/{clean}"))
                        }
                    } else {
                        Some(clean)
                    }
                })
                .collect();
            // H18-01: NEVER swallow initial peer snapshot errors via `.ok().unwrap_or_default()`!
            // Any Git discovery failure, >4096-file cap overflow, or containment/digest failure
            // immediately fails closed as an Infrastructure error BEFORE verification or diff capture.
            let peer_initial_snap: Option<PeerInPlaceCertSnapshot> = if wo.worktree_path.is_none() {
                match capture_peer_in_place_snapshot(peer_cert_root, &peer_hints_norm, is_git) {
                    Ok(snap) => Some(snap),
                    Err(e) => {
                        wo.verify_passed = Some(false);
                        mark_work_order_failed(
                            &mut wo,
                            WorkOrderFailureCategory::Infrastructure,
                            format!("Falha ao descobrir/certificar escopo in-place do peer: {e}"),
                        );
                        None
                    }
                }
            } else {
                None
            };
            if wo.error.is_none() {
                if let Some(vcmd) = wo.verify_cmd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    let _vguard = verify_gate().lock().await;
                    let pre_sha = if let Some(ref wt_str) = wo.worktree_path {
                        match capture_full_worktree_diff_bytes(Path::new(wt_str)) {
                            Ok(b) => Some(Ok(sha256_bytes(&b))),
                            Err(e) => Some(Err(e.to_string())),
                        }
                    } else {
                        None
                    };
                    let pre_in_place = if wo.worktree_path.is_none() {
                        Some(capture_peer_in_place_snapshot(peer_cert_root, &peer_hints_norm, is_git))
                    } else {
                        None
                    };
                    let ws = workspace_dir.clone();
                    let rr = effective_repo_root.clone();
                    let vc = vcmd.to_string();
                    let vt0 = Instant::now();
                    let peer_dl = Instant::now() + Duration::from_secs(90);
                    let shell_res = tokio::task::spawn_blocking(move || {
                        run_shell_in_dir_with_deadline_typed(&ws, Some(&rr), &vc, peer_dl)
                    })
                    .await
                    .unwrap_or_else(|e| ShellRunOutcome {
                        ok: false,
                        output: format!("verify thread error: {e}"),
                        timed_out: false,
                        infra_error: true,
                    });
                    let mut ok = shell_res.ok;
                    let mut out = shell_res.output;
                    let mut verify_infra_fail = shell_res.timed_out || shell_res.infra_error;
                    if ok {
                        if let Some(ref wt_str) = wo.worktree_path {
                            match (pre_sha, capture_full_worktree_diff_bytes(Path::new(wt_str))) {
                                (Some(Err(e)), _) => {
                                    ok = false;
                                    verify_infra_fail = true;
                                    out = format!("Falha ao capturar snapshot pré-verificação da worktree do peer: {e}\n{out}");
                                }
                                (_, Err(e)) => {
                                    ok = false;
                                    verify_infra_fail = true;
                                    out = format!("Falha ao capturar snapshot pós-verificação da worktree do peer: {e}\n{out}");
                                }
                                (Some(Ok(pre)), Ok(post_bytes)) => {
                                    let post_sha = sha256_bytes(&post_bytes);
                                    if pre != post_sha {
                                        ok = false;
                                        verify_infra_fail = true;
                                        out = format!("TOCTOU rejeitado: a worktree do peer mudou durante a verificação final (pre != post).\n{out}");
                                    } else if post_bytes.is_empty() {
                                        ok = false;
                                        out = format!("Certificado rejeitado: nenhum patch verificável produzido na worktree do peer.\n{out}");
                                    } else {
                                        peer_verified_patch_sha = Some(post_sha);
                                    }
                                }
                                (None, Ok(_)) => {
                                    ok = false;
                                    verify_infra_fail = true;
                                    out = format!("Certificado ausente para worktree do peer.\n{out}");
                                }
                            }
                        } else {
                            // H16-02 + H17-02: Re-discover BOTH scope AND binary-safe digest after verify,
                            // failing closed on discovery error, empty scope, or any newly dirty / mutated file!
                            let post_in_place =
                                capture_peer_in_place_snapshot(peer_cert_root, &peer_hints_norm, is_git);
                            match (pre_in_place, post_in_place) {
                                (Some(Ok(pre)), Ok(post)) if pre == post => {
                                    peer_in_place_cert = Some(post);
                                }
                                (Some(Err(e)), _) => {
                                    ok = false;
                                    verify_infra_fail = true;
                                    out = format!("Falha ao certificar escopo in-place pré-verificação do peer: {e}\n{out}");
                                }
                                (_, Err(e)) => {
                                    ok = false;
                                    verify_infra_fail = true;
                                    out = format!("Falha ao certificar escopo in-place pós-verificação do peer: {e}\n{out}");
                                }
                                _ => {
                                    ok = false;
                                    verify_infra_fail = true;
                                    out = format!(
                                        "TOCTOU/escopo rejeitado: escopo ou conteúdo in-place do peer mudou durante a verificação final (pre != post).\n{out}"
                                    );
                                }
                            }
                        }
                    }
                    if !ok {
                        wo.failure_category = Some(if verify_infra_fail {
                            WorkOrderFailureCategory::Infrastructure
                        } else {
                            WorkOrderFailureCategory::ModelQuality
                        });
                    }
                    wo.verify_passed = Some(ok);
                    wo.verify_output = Some(out.clone());
                    let _ = db.add_work_order_step(
                        &wo.id,
                        2,
                        "verifier",
                        Some("final_verify"),
                        vcmd,
                        &truncate(&out, 800),
                        vt0.elapsed().as_millis() as i64,
                    );
                }
            }
            if is_git && wo.error.is_none() {
                // H17-03 + H18-01: In-place mode NEVER falls back to `git add -N .` AND NEVER falls back
                // to an empty scope when snapshot discovery failed!
                let cap_res = if let Some(ref wt_str) = wo.worktree_path {
                    capture_git_diff(Path::new(wt_str))
                } else {
                    match peer_in_place_cert.as_ref().or(peer_initial_snap.as_ref()) {
                        Some(snap) => {
                            let scope_set: HashSet<String> = snap.scope.iter().cloned().collect();
                            capture_scoped_in_place_diff(peer_cert_root, &scope_set)
                        }
                        None => Err(anyhow!(
                            "Escopo in-place do peer indisponível para captura de diff."
                        )),
                    }
                };
                match cap_res {
                    Ok(d) => wo.git_diff = Some(d),
                    Err(e) => {
                        wo.git_diff = None;
                        wo.verify_passed = Some(false);
                        mark_work_order_failed(
                            &mut wo,
                            WorkOrderFailureCategory::Infrastructure,
                            format!("Falha ao capturar git diff do peer: {e}"),
                        );
                    }
                }
            }
            let (added, removed) = count_diff_lines(wo.git_diff.as_deref().unwrap_or(""));
            wo.diff_lines_added = added;
            wo.diff_lines_removed = removed;
            wo.duration_ms = t0.elapsed().as_millis() as i64;
            let mut passed = wo.error.is_none() && wo.verify_passed.unwrap_or(true);
            // H10-01 + H16-02 + H17-02: Confirm final live snapshot matches exact pre==post scope + SHA-256
            // for BOTH worktree AND in-place peer runs!
            if passed && wo.verify_passed == Some(true) {
                if let Some(ref wt_str) = wo.worktree_path {
                    match (peer_verified_patch_sha.as_deref(), capture_full_worktree_diff_bytes(Path::new(wt_str))) {
                        (Some(certified), Ok(live_bytes)) if !live_bytes.is_empty() && sha256_bytes(&live_bytes) == certified => {
                            wo.verified_patch_sha256 = Some(certified.to_string());
                        }
                        (Some(_), Ok(_)) => {
                            passed = false;
                            wo.verify_passed = Some(false);
                            wo.verified_patch_sha256 = None;
                            mark_work_order_failed(
                                &mut wo,
                                WorkOrderFailureCategory::Infrastructure,
                                "TOCTOU bloqueado: o diff na worktree do peer mudou após a verificação.",
                            );
                        }
                        (_, Err(e)) => {
                            passed = false;
                            wo.verify_passed = Some(false);
                            wo.verified_patch_sha256 = None;
                            mark_work_order_failed(
                                &mut wo,
                                WorkOrderFailureCategory::Infrastructure,
                                format!("Falha ao certificar snapshot final da worktree do peer: {e}"),
                            );
                        }
                        (None, Ok(_)) => {
                            passed = false;
                            wo.verify_passed = Some(false);
                            wo.verified_patch_sha256 = None;
                            mark_work_order_failed(
                                &mut wo,
                                WorkOrderFailureCategory::Infrastructure,
                                "Peer Work Order sem certificado SHA-256 de verificação — re-verifique antes de aplicar.",
                            );
                        }
                    }
                } else if wo.verify_cmd.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false) {
                    let final_snap =
                        capture_peer_in_place_snapshot(peer_cert_root, &peer_hints_norm, is_git);
                    match (peer_in_place_cert.as_ref(), final_snap) {
                        (Some(certified), Ok(live)) if *certified == live => {
                            wo.verified_patch_sha256 = Some(certified.digest.clone());
                        }
                        (Some(_), Ok(_)) => {
                            passed = false;
                            wo.verify_passed = Some(false);
                            wo.verified_patch_sha256 = None;
                            mark_work_order_failed(
                                &mut wo,
                                WorkOrderFailureCategory::Infrastructure,
                                "TOCTOU bloqueado: escopo ou arquivos in-place do peer mudaram após a verificação.",
                            );
                        }
                        (Some(_), Err(e)) => {
                            passed = false;
                            wo.verify_passed = Some(false);
                            wo.verified_patch_sha256 = None;
                            mark_work_order_failed(
                                &mut wo,
                                WorkOrderFailureCategory::Infrastructure,
                                format!("Falha ao certificar snapshot final in-place do peer: {e}"),
                            );
                        }
                        (None, _) => {
                            passed = false;
                            wo.verify_passed = Some(false);
                            wo.verified_patch_sha256 = None;
                            mark_work_order_failed(
                                &mut wo,
                                WorkOrderFailureCategory::Infrastructure,
                                "Peer Work Order in-place sem certificado de verificação — re-verifique antes de concluir.",
                            );
                        }
                    }
                }
            }
            if passed {
                wo.status = "succeeded".into();
            } else {
                wo.status = "failed".into();
                wo.failure_category
                    .get_or_insert(WorkOrderFailureCategory::ModelQuality);
            }
            wo.quality_score = compute_work_order_quality_score(
                &wo.status,
                wo.verify_passed,
                added + removed,
                1,
                wo.max_steps,
                0,
                !wo.files_hint.is_empty(),
            );
        }
        Err(e) => {
            mark_work_order_failed(
                &mut wo,
                WorkOrderFailureCategory::Infrastructure,
                e.to_string(),
            );
            wo.duration_ms = t0.elapsed().as_millis() as i64;
            let _ = db.add_work_order_step(
                &wo.id,
                1,
                "peer",
                Some(&provider),
                "Peer subscription execution",
                &format!("ERROR: {e}"),
                wo.duration_ms,
            );
        }
    }

    // R7 (P0-3): Guarantee every finished Work Order carries a terminal status.
    if wo.status == "running" || wo.status == "queued" {
        let msg = wo
            .error
            .clone()
            .unwrap_or_else(|| "Work Order encerrou em estado não-terminal.".to_string());
        mark_work_order_failed(&mut wo, WorkOrderFailureCategory::Infrastructure, msg);
    }
    wo.finished_at = Some(Utc::now().to_rfc3339());
    append_run_trace_event(
        &wo.id,
        json!({
            "event": "run_end",
            "ts": wo.finished_at,
            "status": wo.status,
            "failure_category": wo.failure_category,
            "verify_passed": wo.verify_passed,
            "steps_taken": wo.steps_taken,
            "duration_ms": wo.duration_ms,
            "local_tokens_in": wo.local_tokens_in,
            "local_tokens_out": wo.local_tokens_out,
            "diff_lines_added": wo.diff_lines_added,
            "diff_lines_removed": wo.diff_lines_removed,
            "error": wo.error,
        }),
    );
    db.update_work_order(&wo)?;
    crate::adaptive::record_work_order_outcome(&db, &cfg, &wo);
    let peer_outcome = authoritative_work_order_outcome(&wo);
    let _ = db.log_event_with_wo(
        "offload",
        &provider,
        &format!("Peer Work Order {} ({})", wo.title, wo.status),
        &peer_outcome,
        0,
        0,
        Some(&wo.id),
    );
    emit(&tx, "work_order_updated", json!({"id": wo.id, "status": wo.status}));
    crate::telemetry::invalidate_metrics_cache();
    Ok(wo)
}

fn work_order_inflight_set() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static IN_FLIGHT: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    IN_FLIGHT.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

/// H11-04: Atomic per-work-order mutation guard serializing `apply_worktree_to_repo` and `escalate_work_order`.
struct WorkOrderMutationGuard {
    wo_id: String,
}

impl WorkOrderMutationGuard {
    fn acquire(wo_id: &str) -> Result<Self> {
        let mut guard = work_order_inflight_set()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !guard.insert(wo_id.to_string()) {
            return Err(anyhow!(
                "Work Order `{wo_id}` já possui uma operação em andamento (aplicação ou escalonamento). Aguarde concluir."
            ));
        }
        Ok(Self {
            wo_id: wo_id.to_string(),
        })
    }
}

impl Drop for WorkOrderMutationGuard {
    fn drop(&mut self) {
        let mut guard = work_order_inflight_set()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.remove(&self.wo_id);
    }
}

fn validate_isolated_workspace(wt_root: &Path, candidate: &Path) -> Result<PathBuf> {
    let canon_root = std::fs::canonicalize(wt_root)
        .map_err(|e| anyhow!("worktree raiz inválida `{}`: {e}", wt_root.display()))?;
    if !candidate.is_dir() {
        return Err(anyhow!(
            "diretório `{}` não existe dentro da worktree `{}`",
            candidate.display(),
            canon_root.display()
        ));
    }
    let canon_ws = std::fs::canonicalize(candidate)
        .map_err(|e| anyhow!("falha ao canonicalizar `{}`: {e}", candidate.display()))?;
    if !canon_ws.starts_with(&canon_root) {
        return Err(anyhow!(
            "caminho `{}` escapa da worktree isolada `{}`",
            canon_ws.display(),
            canon_root.display()
        ));
    }
    Ok(canon_ws)
}

fn git_common_dir_canonical(dir: &Path) -> Result<PathBuf> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--git-common-dir"])
        .output()
        .with_context(|| format!("Falha ao consultar `--git-common-dir` em `{}`", dir.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!(
            "`git rev-parse --git-common-dir` falhou em `{}`: {}",
            dir.display(),
            stderr.trim()
        );
    }
    let raw = String::from_utf8(out.stdout)
        .context("Caminho `--git-common-dir` não UTF-8")?;
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        anyhow::bail!("`git rev-parse --git-common-dir` retornou vazio");
    }
    let p = PathBuf::from(trimmed);
    let abs = if p.is_absolute() { p } else { dir.join(p) };
    std::fs::canonicalize(&abs)
        .with_context(|| format!("Falha ao canonicalizar `--git-common-dir` `{}`", abs.display()))
}

/// H11-01 + H21-02: Independently validates that `wt_path` is a live, non-prunable registered
/// Git worktree belonging to `repo_path` (verifying `git worktree list --porcelain` stanza without
/// `prunable`, exact `detect_git_toplevel` root match, identical `--git-common-dir`, AND live
/// checked-out branch match inside the worktree itself!).
fn validate_registered_git_worktree(
    repo_path: &Path,
    wt_path: &Path,
    expected_branch: Option<&str>,
) -> Result<PathBuf> {
    let canon_wt = validate_isolated_workspace(wt_path, wt_path)?;
    let repo_root = match detect_git_toplevel(repo_path)? {
        GitRepoState::GitRoot(root) => root,
        GitRepoState::NotAGitRepo => {
            return Err(anyhow!(
                "Repositório principal `{}` não é um repositório Git válido para validar worktree.",
                repo_path.display()
            ));
        }
    };
    let canon_repo = std::fs::canonicalize(&repo_root)
        .map_err(|e| anyhow!("repositório principal inválido `{}`: {e}", repo_root.display()))?;
    if canon_wt == canon_repo {
        return Err(anyhow!(
            "Worktree isolada aponta para o repositório principal `{}` — bloqueado.",
            canon_repo.display()
        ));
    }
    let out = Command::new("git")
        .arg("-C")
        .arg(&canon_repo)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .context("Falha ao consultar `git worktree list --porcelain`")?;
    if !out.status.success() {
        return Err(anyhow!("`git worktree list` falhou ao validar worktree isolada."));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut cur_path: Option<PathBuf> = None;
    let mut cur_branch: Option<String> = None;
    let mut cur_prunable = false;
    let mut matched = false;
    let check_entry = |p: &Option<PathBuf>, b: &Option<String>, prunable: bool, matched: &mut bool| {
        if prunable {
            return;
        }
        if let Some(wp) = p {
            if let Ok(cwp) = std::fs::canonicalize(wp) {
                if cwp == canon_wt {
                    let branch_ok = match expected_branch.map(str::trim).filter(|s| !s.is_empty()) {
                        Some(exp) => b
                            .as_deref()
                            .map(|actual| actual == exp || actual.strip_prefix("refs/heads/") == Some(exp))
                            .unwrap_or(false),
                        None => true,
                    };
                    if branch_ok {
                        *matched = true;
                    }
                }
            }
        }
    };
    for line in stdout.lines() {
        if line.trim().is_empty() {
            check_entry(&cur_path, &cur_branch, cur_prunable, &mut matched);
            cur_path = None;
            cur_branch = None;
            cur_prunable = false;
        } else if let Some(p) = line.strip_prefix("worktree ") {
            cur_path = Some(PathBuf::from(p));
        } else if let Some(b) = line.strip_prefix("branch ") {
            cur_branch = Some(b.trim().to_string());
        } else if line == "prunable" || line.starts_with("prunable ") {
            cur_prunable = true;
        }
    }
    check_entry(&cur_path, &cur_branch, cur_prunable, &mut matched);
    if !matched {
        return Err(anyhow!(
            "Worktree `{}` não está registrada (ou está prunable/stale) em `{}` na branch esperada ({:?}) — escalonamento/aplicação bloqueado.",
            canon_wt.display(),
            canon_repo.display(),
            expected_branch
        ));
    }
    // H21-02: Verify the worktree directory ITSELF resolves as a Git root matching `canon_wt`,
    // shares the exact `--git-common-dir` of `canon_repo`, and is actually checked out on `expected_branch`!
    let wt_top = match detect_git_toplevel(&canon_wt)? {
        GitRepoState::GitRoot(r) => std::fs::canonicalize(&r)
            .with_context(|| format!("Falha ao canonicalizar toplevel `{}` da worktree", r.display()))?,
        GitRepoState::NotAGitRepo => {
            return Err(anyhow!(
                "Worktree `{}` não possui metadados `.git` válidos (NotAGitRepo) — bloqueado.",
                canon_wt.display()
            ));
        }
    };
    if wt_top != canon_wt {
        return Err(anyhow!(
            "Worktree `{}` resolve para repositório divergente `{}` — bloqueado.",
            canon_wt.display(),
            wt_top.display()
        ));
    }
    let repo_common = git_common_dir_canonical(&canon_repo)?;
    let wt_common = git_common_dir_canonical(&canon_wt)?;
    if wt_common != repo_common {
        return Err(anyhow!(
            "Worktree `{}` pertence a outro repositório Git (`{}` != `{}`) — bloqueado.",
            canon_wt.display(),
            wt_common.display(),
            repo_common.display()
        ));
    }
    // M23-01 defense-in-depth: verify forward `.git` -> `--absolute-git-dir` AND administrative
    // `gitdir` backlink even when `expected_branch` is `None`!
    let wt_git_dir = git_dir_canonical(&canon_wt)?;
    verify_linked_worktree_live(&canon_wt, &wt_git_dir)?;
    if let Some(exp) = expected_branch.map(str::trim).filter(|s| !s.is_empty()) {
        let br_out = Command::new("git")
            .arg("-C")
            .arg(&canon_wt)
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .output()
            .with_context(|| format!("Falha ao verificar branch atual em `{}`", canon_wt.display()))?;
        if !br_out.status.success() {
            return Err(anyhow!(
                "Falha ao ler branch ativa na worktree `{}`.",
                canon_wt.display()
            ));
        }
        let actual_br = String::from_utf8_lossy(&br_out.stdout).trim().to_string();
        if actual_br != exp {
            return Err(anyhow!(
                "Worktree `{}` está na branch `{actual_br}` (esperada `{exp}`) — bloqueado.",
                canon_wt.display()
            ));
        }
    }
    Ok(canon_wt)
}

/// M23-01: Resolves the checkout-specific Git administrative directory (`--absolute-git-dir`),
/// distinct for every linked worktree even when multiple worktrees share `--git-common-dir`!
fn git_dir_canonical(dir: &Path) -> Result<PathBuf> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--absolute-git-dir"])
        .output()
        .with_context(|| format!("Falha ao consultar `--absolute-git-dir` em `{}`", dir.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!(
            "`git rev-parse --absolute-git-dir` falhou em `{}`: {}",
            dir.display(),
            stderr.trim()
        );
    }
    let raw = String::from_utf8(out.stdout)
        .context("Caminho `--absolute-git-dir` não UTF-8")?;
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        anyhow::bail!("`git rev-parse --absolute-git-dir` retornou vazio");
    }
    let p = PathBuf::from(trimmed);
    let abs = if p.is_absolute() { p } else { dir.join(p) };
    std::fs::canonicalize(&abs)
        .with_context(|| format!("Falha ao canonicalizar `--absolute-git-dir` `{}`", abs.display()))
}

/// M23-02: Stable OS filesystem identity for a Git administrative directory (`.git` or
/// `.git/worktrees/<name>`). Legitimate Git operations (`commit`, `checkout`, `add`, `merge`)
/// never recreate the directory itself, whereas wipe-and-reinit (`rm -rf .git && git init`) or
/// same-lineage repository replacement ALWAYS changes the directory's OS identity!
#[derive(Debug, Clone, PartialEq, Eq)]
struct DirFsIdentity {
    #[cfg(windows)]
    volume_serial: u32,
    #[cfg(windows)]
    file_index: u64,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    created_ns: Option<u128>,
}

#[cfg(windows)]
fn capture_dir_fs_identity(dir: &Path) -> Result<DirFsIdentity> {
    let (volume_serial, file_index) = win_handle::inspect_dir_identity(dir)?;
    Ok(DirFsIdentity {
        volume_serial,
        file_index,
    })
}

#[cfg(unix)]
fn capture_dir_fs_identity(dir: &Path) -> Result<DirFsIdentity> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(dir)
        .with_context(|| format!("Falha ao ler metadados de filesystem para `{}`", dir.display()))?;
    let created_ns = meta
        .created()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos());
    Ok(DirFsIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
        created_ns,
    })
}

/// M22-02 + M23-01 + M23-02: Preserved Git checkout identity captured during escalation preflight
/// and revalidated post-provider so an in-place checkout can NEVER silently lose `.git`, substitute
/// a sibling linked worktree's administrative directory, pass corrupt history as unborn, or be
/// wiped-and-reinitialized / replaced with a same-lineage clone!
#[derive(Debug, Clone, PartialEq, Eq)]
enum EscalationGitIdentity {
    NotAGitRepo,
    GitCheckout {
        canon_root: PathBuf,
        canon_git_dir: PathBuf,
        canon_common_dir: PathBuf,
        git_dir_fs_id: DirFsIdentity,
        common_dir_fs_id: DirFsIdentity,
        is_linked_worktree: bool,
        root_commits: Vec<String>,
    },
}

/// M23-02 + N23-01: Returns the root commit OID(s) reachable from `HEAD`, returning `Ok(Vec::new())`
/// ONLY when `HEAD` is a symbolic ref pointing to a genuinely ABSENT branch (unborn repository).
/// Any existing branch whose commit object or history graph is unreadable/corrupt FAILS CLOSED!
fn git_head_root_commits(dir: &Path, canon_git_dir: &Path, canon_common_dir: &Path) -> Result<Vec<String>> {
    let verify_head = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .output()
        .with_context(|| format!("Falha ao verificar HEAD em `{}`", dir.display()))?;
    if verify_head.status.success() {
        // HEAD resolves to an OID -> commit object AND root history MUST be intact (NEVER treat errors as unborn!)
        let cat = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["cat-file", "-e", "HEAD^{commit}"])
            .output()
            .with_context(|| format!("Falha ao validar objeto commit de HEAD em `{}`", dir.display()))?;
        if !cat.status.success() {
            let stderr = String::from_utf8_lossy(&cat.stderr);
            anyhow::bail!(
                "Objeto commit de HEAD inacessível ou corrompido em `{}`: {}",
                dir.display(),
                stderr.trim()
            );
        }
        let rev_list = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["rev-list", "--max-parents=0", "HEAD"])
            .output()
            .with_context(|| format!("Falha ao consultar root commits de HEAD em `{}`", dir.display()))?;
        if !rev_list.status.success() {
            let stderr = String::from_utf8_lossy(&rev_list.stderr);
            anyhow::bail!(
                "Falha ao percorrer histórico de HEAD em `{}` (histórico corrompido/incompleto): {}",
                dir.display(),
                stderr.trim()
            );
        }
        let mut roots: Vec<String> = String::from_utf8_lossy(&rev_list.stdout)
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        roots.sort();
        roots.dedup();
        if roots.is_empty() {
            anyhow::bail!("`git rev-list --max-parents=0 HEAD` retornou vazio para HEAD existente em `{}`.", dir.display());
        }
        return Ok(roots);
    }

    // `rev-parse --verify HEAD` failed: distinguish genuinely unborn symbolic ref vs broken/corrupt ref!
    // L25-03: Use `--no-recurse` so we inspect the IMMEDIATE target of `HEAD` (never letting a
    // chained symref like `HEAD -> refs/tags/alias -> refs/heads/missing` bypass namespace checks).
    let sym = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["symbolic-ref", "--quiet", "--no-recurse", "HEAD"])
        .output()
        .with_context(|| format!("Falha ao consultar symbolic-ref HEAD em `{}`", dir.display()))?;
    if !sym.status.success() {
        let rev_err = String::from_utf8_lossy(&verify_head.stderr);
        let sym_err = String::from_utf8_lossy(&sym.stderr);
        anyhow::bail!(
            "Estado de HEAD inválido/corrompido em `{}` (rev-parse: {}; symbolic-ref: {})",
            dir.display(),
            rev_err.trim(),
            sym_err.trim()
        );
    }
    let sym_ref = String::from_utf8_lossy(&sym.stdout)
        .trim_end_matches(['\r', '\n'])
        .to_string();
    // M24-01 + L25-03: Immediate unborn HEAD target must strictly be a direct branch under `refs/heads/`.
    if !sym_ref.starts_with("refs/heads/") || sym_ref.len() <= "refs/heads/".len() {
        anyhow::bail!(
            "`symbolic-ref --no-recurse HEAD` inválido ou fora de `refs/heads/` (`{sym_ref}`) em `{}`.",
            dir.display()
        );
    }
    // L25-03: Explicitly reject chained symbolic references (e.g. `HEAD -> refs/heads/alias -> refs/heads/missing`)
    // and operational ref-store errors; a direct unborn branch leaf must exit with code 1 (not a symref).
    let nested_sym = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["symbolic-ref", "--quiet", "--no-recurse", &sym_ref])
        .output()
        .with_context(|| format!("Falha ao validar cadeia symbolic-ref para `{sym_ref}` em `{}`", dir.display()))?;
    match nested_sym.status.code() {
        Some(1) => {} // Confirmed NOT a symbolic ref (direct unborn leaf target)
        Some(0) => {
            let nested_target = String::from_utf8_lossy(&nested_sym.stdout)
                .trim_end_matches(['\r', '\n'])
                .to_string();
            anyhow::bail!(
                "Cadeia de symbolic-ref não suportada em `{}`: HEAD -> `{sym_ref}` -> `{nested_target}`.",
                dir.display()
            );
        }
        other => {
            let stderr = String::from_utf8_lossy(&nested_sym.stderr);
            anyhow::bail!(
                "Erro operacional ao validar symbolic-ref `{sym_ref}` em `{}` (exit={other:?}): {}",
                dir.display(),
                stderr.trim()
            );
        }
    }
    // M24-01: Require DEFINITIVE evidence of branch absence (`show-ref --verify --quiet` exit == 1)
    // and healthy ref-store lookup (`show-ref --heads` exit in {0, 1}), rejecting BOTH existing
    // branches (exit 0 -> corrupt commit) AND operational/packed-refs errors (exit 128 / signal)!
    let show_ref = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["show-ref", "--verify", "--quiet", &sym_ref])
        .output()
        .with_context(|| format!("Falha ao consultar `show-ref` para `{sym_ref}` em `{}`", dir.display()))?;
    match show_ref.status.code() {
        Some(0) => {
            anyhow::bail!(
                "Branch `{sym_ref}` existe em `{}` mas HEAD não resolve para commit válido (histórico corrompido).",
                dir.display()
            );
        }
        Some(1) => {} // Definitive Git "ref not found"
        other => {
            let stderr = String::from_utf8_lossy(&show_ref.stderr);
            anyhow::bail!(
                "Erro operacional ao consultar referência `{sym_ref}` em `{}` (exit={other:?}): {}",
                dir.display(),
                stderr.trim()
            );
        }
    }
    let heads_check = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["show-ref", "--heads"])
        .output()
        .with_context(|| format!("Falha ao validar ref store (`show-ref --heads`) em `{}`", dir.display()))?;
    if !matches!(heads_check.status.code(), Some(0) | Some(1)) {
        let stderr = String::from_utf8_lossy(&heads_check.stderr);
        anyhow::bail!(
            "Ref store (`packed-refs`/heads) ilegível ou corrompido em `{}` (exit={:?}): {}",
            dir.display(),
            heads_check.status.code(),
            stderr.trim()
        );
    }
    let loose_in_git = canon_git_dir.join(&sym_ref);
    let loose_in_common = canon_common_dir.join(&sym_ref);
    if loose_in_git.try_exists().unwrap_or(true) || loose_in_common.try_exists().unwrap_or(true) {
        anyhow::bail!(
            "Arquivo de ref `{sym_ref}` existe em disco em `{}` mas não resolve (ref corrompida).",
            dir.display()
        );
    }
    Ok(Vec::new())
}

fn verify_linked_worktree_live(canon_root: &Path, expected_git_dir: &Path) -> Result<()> {
    let dot_git_file = canon_root.join(".git");
    if !dot_git_file.is_file() {
        anyhow::bail!(
            "Worktree vinculada `{}` perdeu seu ponteiro `.git`.",
            canon_root.display()
        );
    }
    // M23-01: Verify `.git` forward pointer matches `expected_git_dir` AND administrative `gitdir`
    // backlink points strictly back to `canon_root/.git` (blocks sibling-worktree substitution!).
    let dot_git_raw = std::fs::read_to_string(&dot_git_file)
        .with_context(|| format!("Falha ao ler `{}`", dot_git_file.display()))?;
    let target_raw = dot_git_raw
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("gitdir:"))
        .map(|s| s.trim_start().trim_end_matches(['\r', '\n']))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Arquivo `.git` malformado em `{}`", canon_root.display()))?;
    let target_path = PathBuf::from(target_raw);
    let resolved_target = if target_path.is_absolute() {
        target_path
    } else {
        canon_root.join(target_path)
    };
    let canon_target = std::fs::canonicalize(&resolved_target).with_context(|| {
        format!("Ponteiro `.git` aponta para diretório inexistente `{}`", resolved_target.display())
    })?;
    if canon_target != expected_git_dir {
        anyhow::bail!(
            "Ponteiro `.git` da worktree `{}` diverge do diretório administrativo esperado (`{}` != `{}`).",
            canon_root.display(),
            canon_target.display(),
            expected_git_dir.display()
        );
    }
    let backlink_file = expected_git_dir.join("gitdir");
    let backlink_raw = std::fs::read_to_string(&backlink_file).with_context(|| {
        format!("Backlink `gitdir` ausente em `{}`", expected_git_dir.display())
    })?;
    let backlink_trimmed = backlink_raw.trim_end_matches(['\r', '\n']);
    let backlink_path = PathBuf::from(backlink_trimmed);
    let backlink_abs = if backlink_path.is_absolute() {
        backlink_path
    } else {
        expected_git_dir.join(backlink_path)
    };
    let canon_backlink = std::fs::canonicalize(&backlink_abs).with_context(|| {
        format!("Backlink `gitdir` inválido em `{}` -> `{}`", backlink_file.display(), backlink_abs.display())
    })?;
    let canon_dot_git = std::fs::canonicalize(&dot_git_file)?;
    if canon_backlink != canon_dot_git {
        anyhow::bail!(
            "Backlink administrativo `{}` não corresponde a `{}` (possível substituição por worktree irmã).",
            canon_backlink.display(),
            canon_dot_git.display()
        );
    }

    let out = Command::new("git")
        .arg("-C")
        .arg(canon_root)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .context("Falha ao consultar `git worktree list --porcelain` na worktree vinculada")?;
    if !out.status.success() {
        anyhow::bail!("`git worktree list` falhou ao revalidar worktree vinculada.");
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut cur_path: Option<PathBuf> = None;
    let mut cur_prunable = false;
    let mut matched = false;
    let check_entry = |p: &Option<PathBuf>, prunable: bool, matched: &mut bool| {
        if prunable {
            return;
        }
        if let Some(wp) = p {
            if let Ok(cwp) = std::fs::canonicalize(wp) {
                if cwp == canon_root {
                    *matched = true;
                }
            }
        }
    };
    for line in stdout.lines() {
        if line.trim().is_empty() {
            check_entry(&cur_path, cur_prunable, &mut matched);
            cur_path = None;
            cur_prunable = false;
        } else if let Some(p) = line.strip_prefix("worktree ") {
            cur_path = Some(PathBuf::from(p));
        } else if line == "prunable" || line.starts_with("prunable ") {
            cur_prunable = true;
        }
    }
    check_entry(&cur_path, cur_prunable, &mut matched);
    if !matched {
        anyhow::bail!(
            "Worktree vinculada `{}` ficou ausente ou prunable durante o escalonamento in-place.",
            canon_root.display()
        );
    }
    Ok(())
}

fn capture_escalation_git_identity(target_dir: &Path) -> Result<EscalationGitIdentity> {
    match detect_git_toplevel(target_dir)? {
        GitRepoState::NotAGitRepo => Ok(EscalationGitIdentity::NotAGitRepo),
        GitRepoState::GitRoot(root) => {
            let canon_root = std::fs::canonicalize(&root)
                .with_context(|| format!("Falha ao canonicalizar raiz Git `{}`", root.display()))?;
            let canon_git_dir = git_dir_canonical(&canon_root)?;
            let canon_common_dir = git_common_dir_canonical(&canon_root)?;
            let git_dir_fs_id = capture_dir_fs_identity(&canon_git_dir)?;
            let common_dir_fs_id = capture_dir_fs_identity(&canon_common_dir)?;
            let is_linked_worktree = canon_root.join(".git").is_file();
            if is_linked_worktree {
                verify_linked_worktree_live(&canon_root, &canon_git_dir)?;
            }
            let root_commits = git_head_root_commits(&canon_root, &canon_git_dir, &canon_common_dir)?;
            Ok(EscalationGitIdentity::GitCheckout {
                canon_root,
                canon_git_dir,
                canon_common_dir,
                git_dir_fs_id,
                common_dir_fs_id,
                is_linked_worktree,
                root_commits,
            })
        }
    }
}

fn verify_in_place_escalation_git_identity(
    target_dir: &Path,
    preflight: &EscalationGitIdentity,
) -> Result<Option<PathBuf>> {
    match (preflight, detect_git_toplevel(target_dir)?) {
        (EscalationGitIdentity::NotAGitRepo, GitRepoState::NotAGitRepo) => Ok(None),
        (EscalationGitIdentity::NotAGitRepo, GitRepoState::GitRoot(new_root)) => {
            anyhow::bail!(
                "Workspace in-place não-Git `{}` ganhou repositório Git inesperado (`{}`) durante o escalonamento — divergência de identidade.",
                target_dir.display(),
                new_root.display()
            );
        }
        (EscalationGitIdentity::GitCheckout { canon_root, .. }, GitRepoState::NotAGitRepo) => {
            anyhow::bail!(
                "Checkout Git `{}` perdeu metadados `.git` durante o escalonamento in-place (NotAGitRepo) — resultado invalidado.",
                canon_root.display()
            );
        }
        (
            EscalationGitIdentity::GitCheckout {
                canon_root,
                canon_git_dir,
                canon_common_dir,
                git_dir_fs_id,
                common_dir_fs_id,
                is_linked_worktree,
                root_commits,
            },
            GitRepoState::GitRoot(post_root_raw),
        ) => {
            let post_root = std::fs::canonicalize(&post_root_raw).with_context(|| {
                format!("Falha ao canonicalizar raiz Git pós-escalonamento `{}`", post_root_raw.display())
            })?;
            if post_root != *canon_root {
                anyhow::bail!(
                    "Raiz Git mudou durante escalonamento in-place (`{}` -> `{}`) — bloqueado.",
                    canon_root.display(),
                    post_root.display()
                );
            }
            let post_git_dir = git_dir_canonical(&post_root)?;
            if post_git_dir != *canon_git_dir {
                anyhow::bail!(
                    "Diretório administrativo Git (`--absolute-git-dir`) mudou durante escalonamento in-place (`{}` -> `{}`) — bloqueado.",
                    canon_git_dir.display(),
                    post_git_dir.display()
                );
            }
            let post_common = git_common_dir_canonical(&post_root)?;
            if post_common != *canon_common_dir {
                anyhow::bail!(
                    "Repositório comum Git mudou durante escalonamento in-place (`{}` -> `{}`) — bloqueado.",
                    canon_common_dir.display(),
                    post_common.display()
                );
            }
            let post_git_dir_fs_id = capture_dir_fs_identity(&post_git_dir)?;
            if post_git_dir_fs_id != *git_dir_fs_id {
                anyhow::bail!(
                    "Identidade de filesystem do diretório administrativo Git `{}` mudou (possível wipe+reinit ou substituição de repositório) — bloqueado.",
                    post_git_dir.display()
                );
            }
            let post_common_fs_id = capture_dir_fs_identity(&post_common)?;
            if post_common_fs_id != *common_dir_fs_id {
                anyhow::bail!(
                    "Identidade de filesystem do repositório comum Git `{}` mudou durante escalonamento in-place — bloqueado.",
                    post_common.display()
                );
            }
            let post_is_linked = post_root.join(".git").is_file();
            if post_is_linked != *is_linked_worktree {
                anyhow::bail!(
                    "Tipo de checkout `.git` mudou durante escalonamento in-place em `{}` — bloqueado.",
                    post_root.display()
                );
            }
            if *is_linked_worktree {
                verify_linked_worktree_live(&post_root, canon_git_dir)?;
            }
            let post_roots = git_head_root_commits(&post_root, &post_git_dir, &post_common)?;
            if !root_commits.is_empty() && !post_roots.iter().any(|r| root_commits.contains(r)) {
                anyhow::bail!(
                    "Checkout Git `{}` teve histórico/repositório substituído durante escalonamento in-place (root commits divergentes) — bloqueado.",
                    post_root.display()
                );
            }
            Ok(Some(post_root))
        }
    }
}

/// H11-01 + H20-01 + M22-02: Preflight escalation workspace AND fallible Git identity capture
/// strictly BEFORE transitioning to `running` or invoking any frontier provider CLI!
fn preflight_escalation_target(wo: &WorkOrder) -> Result<(String, EscalationGitIdentity)> {
    let target_dir = if wo.use_worktree {
        let wt = wo.worktree_path.as_deref().ok_or_else(|| {
            anyhow!(
                "Escalonamento bloqueado: Work Order `{}` exigiu worktree isolada, mas nenhuma worktree está ativa.",
                wo.id
            )
        })?;
        let canon = validate_registered_git_worktree(
            Path::new(&wo.repo_path),
            Path::new(wt),
            wo.branch_name.as_deref(),
        )?;
        canon.to_string_lossy().to_string()
    } else {
        let p = Path::new(&wo.repo_path);
        if !p.is_dir() {
            return Err(anyhow!(
                "Repositório `{}` não encontrado para escalonamento.",
                wo.repo_path
            ));
        }
        std::fs::canonicalize(p)
            .with_context(|| format!("Falha ao canonicalizar diretório `{}` para escalonamento", p.display()))?
            .to_string_lossy()
            .to_string()
    };
    let git_identity = capture_escalation_git_identity(Path::new(&target_dir)).with_context(|| {
        format!(
            "Escalonamento bloqueado — estado Git indeterminado em `{target_dir}` (provider não foi invocado)"
        )
    })?;
    Ok((target_dir, git_identity))
}

pub async fn escalate_work_order(
    db: &Db,
    cfg: &EquinoxConfig,
    tx: &broadcast::Sender<String>,
    wo_id: &str,
    target_provider: &str,
) -> Result<WorkOrder> {
    let _mutation_guard = WorkOrderMutationGuard::acquire(wo_id)?;
    let mut wo = db
        .get_work_order(wo_id)?
        .ok_or_else(|| anyhow!("Work order {wo_id} not found"))?;

    // H11-01 + H20-01 + M22-02: Complete worktree validation AND fallible Git identity capture
    // strictly BEFORE invoking the escalation provider! On indeterminate Git state, persist
    // terminal Infrastructure failure and return immediately without running any external CLI.
    let (target_dir, preflight_git_identity) = match preflight_escalation_target(&wo) {
        Ok(pair) => pair,
        Err(e) => {
            let err_msg = format!("{e}");
            wo.verify_passed = Some(false);
            wo.verified_patch_sha256 = None;
            mark_work_order_failed(
                &mut wo,
                WorkOrderFailureCategory::Infrastructure,
                truncate(&err_msg, 1200),
            );
            wo.finished_at = Some(Utc::now().to_rfc3339());
            if let Err(db_err) = db.update_work_order(&wo) {
                tracing::error!(
                    work_order_id = %wo.id,
                    "Failed to persist preflight-rejected escalation state: {db_err}"
                );
            } else {
                emit(tx, "work_order_updated", json!({"id": wo.id, "status": "failed"}));
            }
            return Err(e);
        }
    };

    // H11-04: Immediately invalidate any prior verification certificate BEFORE mutating files!
    wo.verified_patch_sha256 = None;
    wo.verify_passed = None;
    wo.status = "running".to_string();
    db.update_work_order(&wo)?;
    emit(tx, "work_order_updated", json!({"id": wo.id, "status": "running"}));

    let prompt = format!(
        "An Equinox local worker attempted this Work Order and needs frontier escalation.\n\n\
        ## Title\n{}\n\n\
        ## Original Specification\n{}\n\n\
        ## Workspace Directory\n{}\n\n\
        ## Local Error / Summary\n{}\n\n\
        ## Verification Output\n{}\n\n\
        ## Current Diff\n```diff\n{}\n```\n\n\
        Please resolve the remaining issue cleanly, verify, and summarize what you fixed.",
        wo.title,
        wo.spec,
        target_dir,
        wo.error
            .as_deref()
            .or(wo.summary.as_deref())
            .unwrap_or("none"),
        truncate(wo.verify_output.as_deref().unwrap_or("none"), 2000),
        truncate(wo.git_diff.as_deref().unwrap_or("(no diff)"), 4000)
    );

    let t0 = Instant::now();
    let res = providers::run_subscription_cli(cfg, target_provider, &prompt, Some(&target_dir)).await;
    match res {
        Ok(out) => {
            wo.assigned_engine = target_provider.to_string();
            wo.summary = Some(truncate(&out, 4000));
            wo.error = None;
            // H19-01 + M19-03 + M20-01 + H21-02: Execute post-escalation worktree identity
            // revalidation, Git discovery, and diff capture inside an explicit closure error
            // boundary so EVERY `?` routes into terminal failure persistence!
            let target_p = Path::new(&target_dir);
            let is_wt = wo.use_worktree || wo.worktree_path.is_some();
            let repo_p = Path::new(&wo.repo_path);
            let exp_br = wo.branch_name.as_deref();
            let esc_diff_res: Result<Option<String>> = (|| {
                if is_wt {
                    validate_registered_git_worktree(repo_p, target_p, exp_br)?;
                    verify_in_place_escalation_git_identity(target_p, &preflight_git_identity)?;
                    return capture_git_diff(target_p).map(Some);
                }
                // M22-02: Verify post-provider Git identity matches preflight identity before
                // accepting in-place escalation (prevents silent `.git` loss/replacement!).
                match verify_in_place_escalation_git_identity(target_p, &preflight_git_identity)? {
                    None => Ok(None),
                    Some(root) => {
                        let dirty = crate::config::collect_git_dirty_paths_z(&root, 4096)?;
                        let scope: HashSet<String> = dirty.into_iter().collect();
                        capture_scoped_in_place_diff(&root, &scope).map(Some)
                    }
                }
            })();
            match esc_diff_res {
                Ok(diff_opt) => {
                    wo.git_diff = diff_opt;
                    wo.status = "escalated".to_string();
                }
                Err(e) => {
                    let err_msg = format!("Escalation completed on {target_provider}, but Git diff capture failed: {e}");
                    wo.git_diff = None;
                    wo.verify_passed = Some(false);
                    mark_work_order_failed(
                        &mut wo,
                        WorkOrderFailureCategory::Infrastructure,
                        truncate(&err_msg, 1200),
                    );
                    wo.finished_at = Some(Utc::now().to_rfc3339());
                    if let Err(db_err) = db.update_work_order(&wo) {
                        tracing::error!(
                            work_order_id = %wo.id,
                            "Failed to persist post-escalation diff-error state: {db_err}"
                        );
                    } else {
                        emit(tx, "work_order_updated", json!({"id": wo.id, "status": "failed"}));
                    }
                    return Err(anyhow!("{err_msg}"));
                }
            }
            wo.finished_at = Some(Utc::now().to_rfc3339());
            db.update_work_order(&wo)?;
            let _ = db.add_work_order_step(
                &wo.id,
                wo.steps_taken + 1,
                "escalator",
                Some(target_provider),
                "Escalated to subscription frontier CLI",
                &truncate(&out, 700),
                t0.elapsed().as_millis() as i64,
            );
            let _ = db.log_event(
                "escalation",
                target_provider,
                &format!("Escalated Work Order {}", wo.title),
                &truncate(&out, 240),
                0,
                0,
            );
            emit(&tx, "work_order_updated", json!({"id": wo.id, "status": "escalated"}));
            Ok(wo)
        }
        Err(e) => {
            // H12-06 / M13-02 / M18-01: Persist terminal `failed` state with explicit Infrastructure
            // category on escalation error BEFORE broadcasting SSE, logging explicitly if DB fails.
            let err_msg = format!("Escalation to {target_provider} failed: {e}");
            mark_work_order_failed(
                &mut wo,
                WorkOrderFailureCategory::Infrastructure,
                truncate(&err_msg, 1200),
            );
            wo.finished_at = Some(Utc::now().to_rfc3339());
            wo.verified_patch_sha256 = None;
            wo.verify_passed = None;
            if let Err(db_err) = db.update_work_order(&wo) {
                tracing::error!(
                    work_order_id = %wo.id,
                    "Failed to persist failed escalation state: {db_err}"
                );
            } else {
                emit(&tx, "work_order_updated", json!({"id": wo.id, "status": "failed"}));
            }
            Err(anyhow!("{err_msg}"))
        }
    }
}

pub fn apply_worktree_to_repo(db: &Db, wo_id: &str) -> Result<WorkOrder> {
    let _mutation_guard = WorkOrderMutationGuard::acquire(wo_id)?;
    let mut wo = db
        .get_work_order(wo_id)?
        .ok_or_else(|| anyhow!("Work order {wo_id} not found"))?;
    if wo.status != "succeeded" || wo.verify_passed != Some(true) {
        return Err(anyhow!(
            "Recusado: Work Order `{wo_id}` só pode ser aplicado após verificação positiva (`status=succeeded` e `verify_passed=true`; atual: status=`{}`, verify_passed={:?}).",
            wo.status,
            wo.verify_passed
        ));
    }
    let wt_str = wo
        .worktree_path
        .clone()
        .ok_or_else(|| anyhow!("Work order has no isolated worktree to apply"))?;
    let wt = Path::new(&wt_str);
    let repo_raw = Path::new(&wo.repo_path);
    let repo_root = match detect_git_toplevel(repo_raw)? {
        GitRepoState::GitRoot(root) => root,
        GitRepoState::NotAGitRepo => {
            return Err(anyhow!(
                "Repositório `{}` não é um repositório Git válido para aplicar worktree.",
                repo_raw.display()
            ));
        }
    };
    let repo = repo_root.as_path();
    validate_registered_git_worktree(repo, wt, wo.branch_name.as_deref())?;

    // Capture exact untruncated raw bytes against HEAD (includes staged + unstaged + intent-to-add, checks git exit status!)
    // and verify SHA-256 matches the exact verified snapshot (zero TOCTOU, zero lossy UTF-8!).
    let raw_diff = capture_full_worktree_diff_bytes(wt)?;
    if raw_diff.is_empty() || raw_diff.iter().all(|b| b.is_ascii_whitespace()) {
        return Err(anyhow!("Worktree has no changes to apply"));
    }
    let live_sha = sha256_bytes(&raw_diff);
    match wo.verified_patch_sha256.as_deref() {
        Some(expected) if expected == live_sha => {}
        Some(_) => {
            return Err(anyhow!(
                "Recusado (TOCTOU): o patch na worktree de `{wo_id}` foi modificado após a verificação. Re-verifique antes de aplicar."
            ));
        }
        None => {
            return Err(anyhow!(
                "Recusado: Work Order `{wo_id}` não possui hash de patch verificado (`verified_patch_sha256`). Re-verifique antes de aplicar."
            ));
        }
    }

    // H2: Pipe the exact verified raw bytes directly into `git apply -` via stdin (ZERO predictable temp patch file on disk!)
    use std::io::Write;
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["apply", "--whitespace=nowarn", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed spawning git apply")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(&raw_diff)
            .context("Failed piping verified patch bytes to git apply stdin")?;
    }
    let out = child
        .wait_with_output()
        .context("Failed waiting for git apply")?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow!("git apply failed: {stderr}"));
    }

    // Clean up temporary worktree & branch after clean apply so .equinox-worktrees never piles up
    cleanup_git_worktree(repo, wt, wo.branch_name.as_deref());
    wo.worktree_path = None;
    wo.status = "applied".to_string();
    db.update_work_order(&wo)?;
    if let Ok(cfg_live) = EquinoxConfig::load_or_init() {
        crate::adaptive::record_work_order_applied(db, &cfg_live, &wo);
    }
    let _ = db.log_event_with_wo(
        "offload",
        "equinox",
        &format!("Applied worktree diff: {}", wo.title),
        &format!("Applied cleanly to {}", wo.repo_path),
        0,
        0,
        Some(&wo.id),
    );
    Ok(wo)
}

/// Deterministic task category classifier for per-category benchmarks across Work Orders and sessions.
pub fn classify_task_category(title: &str, spec: &str, files_hint: &[String]) -> &'static str {
    let hay = format!(
        "{} {} {}",
        title.to_ascii_lowercase(),
        spec.chars().take(400).collect::<String>().to_ascii_lowercase(),
        files_hint.join(" ").to_ascii_lowercase()
    );
    if hay.contains(".test.")
        || hay.contains(".spec.")
        || hay.contains("_test.")
        || hay.contains("unit test")
        || hay.contains("vitest")
        || hay.contains("testes")
        || hay.contains("tests/")
    {
        "tests"
    } else if hay.contains("fix")
        || hay.contains("bug")
        || hay.contains("corrig")
        || hay.contains("erro")
        || hay.contains("broken")
        || hay.contains("crash")
    {
        "bugfix"
    } else if hay.contains("refactor")
        || hay.contains("refator")
        || hay.contains("polish")
        || hay.contains("cleanup")
        || hay.contains("simplif")
        || hay.contains("migrat")
    {
        "refactor"
    } else if hay.contains(".ps1")
        || hay.contains(".sh")
        || hay.contains("scripts/")
        || hay.contains("script")
        || hay.contains("cli")
        || hay.contains("automati")
    {
        "script"
    } else if hay.contains(".md") && !hay.contains(".ts") && !hay.contains(".rs") && !hay.contains(".php") {
        "docs"
    } else if hay.contains("add ")
        || hay.contains("create ")
        || hay.contains("implement")
        || hay.contains("feature")
        || hay.contains("cria")
        || hay.contains("adicion")
    {
        "feature"
    } else {
        "other"
    }
}

pub fn count_diff_lines(diff: &str) -> (i64, i64) {
    let mut added = 0i64;
    let mut removed = 0i64;
    for line in diff.lines() {
        if line.starts_with('+') && !line.starts_with("+++") {
            added += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            removed += 1;
        }
    }
    (added, removed)
}

/// Equinox Unified 4-Pillar Quality Score (0..=100) — exact same scale as Arena & Insights:
/// - 50% Corretude Verificada (`verify_cmd` pass = 50, fail = 0 [hard cap <=38], unverified = 25 [hard cap <=75])
/// - 25% Conformidade / Entrega (non-empty diff = 15 + zero tool errors = 10)
/// - 15% Resiliência / Status Final (`applied` = 15, `succeeded` = 12, `escalated` = 5, `failed` = 0)
/// - 10% Eficiência de Passos (`steps_taken / max_steps`)
pub fn compute_work_order_quality_score(
    status: &str,
    verify_passed: Option<bool>,
    diff_lines: i64,
    steps_taken: i64,
    max_steps: i64,
    tool_errors: i64,
    expected_edits: bool,
) -> i64 {
    if status == "queued" || status == "running" {
        return 0;
    }
    // Pillar 1: Corretude Verificada (50%)
    let correctness_pts: f64 = match verify_passed {
        Some(true) => 50.0,
        Some(false) => 0.0,
        None => {
            if status == "succeeded" || status == "applied" {
                25.0
            } else {
                5.0
            }
        }
    };
    // Pillar 2: Conformidade / Entrega (25% = 15 diff + 10 clean tools)
    let delivery_pts: f64 = if diff_lines > 0 {
        15.0
    } else if !expected_edits && (status == "succeeded" || status == "applied") {
        12.0
    } else {
        0.0
    };
    let err_penalty = (tool_errors as f64 * 3.5).min(10.0);
    let compliance_pts = delivery_pts + (10.0 - err_penalty).max(0.0);

    // Pillar 3: Resiliência / Conclusão (15%)
    let resilience_pts = match status {
        "applied" => 15.0,
        "succeeded" => 12.0,
        "escalated" => 5.0,
        _ => 0.0,
    };

    // Pillar 4: Eficiência (10%)
    let step_ratio = if max_steps > 0 {
        (steps_taken as f64) / (max_steps as f64)
    } else {
        0.5
    };
    let efficiency_pts = if step_ratio <= 0.55 {
        10.0
    } else if step_ratio <= 0.80 {
        7.0
    } else {
        3.0
    };

    let mut total = (correctness_pts + compliance_pts + resilience_pts + efficiency_pts).round() as i64;
    // Honest anti-inflation caps matching Arena & Insights!
    if matches!(verify_passed, Some(false)) || status == "failed" {
        total = total.min(38);
    } else if verify_passed.is_none() {
        // Never inflate unverified deliveries to 85-98/100!
        total = total.min(75);
    }
    total.clamp(0, 100)
}

/// Backfills & recalibrates Work Order quality scores to the Unified v2 4-Pillar Rubric on boot.
pub fn backfill_historical_work_orders(db: &Db, default_model: &str) -> Result<usize> {
    let all = db.list_work_orders(500)?;
    let mut updated = 0usize;
    for mut wo in all {
        if wo.status == "running" || wo.status == "queued" {
            continue;
        }
        let inflated_unverified = wo.verify_passed.is_none() && wo.quality_score > 75;
        let inflated_failed = (matches!(wo.verify_passed, Some(false)) || wo.status == "failed")
            && wo.quality_score > 38;
        let needs_score = wo.quality_score == 0 || inflated_unverified || inflated_failed;
        let needs_model = wo.local_model.trim().is_empty();
        let needs_cat = wo.task_category.trim().is_empty() || wo.task_category == "other";
        if !needs_score && !needs_model && !needs_cat {
            continue;
        }
        if needs_model {
            wo.local_model = if wo.assigned_engine != "local" {
                wo.assigned_engine.clone()
            } else {
                default_model.to_string()
            };
        }
        if needs_cat {
            wo.task_category = classify_task_category(&wo.title, &wo.spec, &wo.files_hint).to_string();
        }
        let (added, removed) = count_diff_lines(wo.git_diff.as_deref().unwrap_or(""));
        wo.diff_lines_added = added;
        wo.diff_lines_removed = removed;
        if wo.duration_ms == 0 {
            if let (Some(s), Some(f)) = (wo.started_at.as_deref(), wo.finished_at.as_deref()) {
                if let (Ok(ts), Ok(tf)) = (
                    chrono::DateTime::parse_from_rfc3339(s),
                    chrono::DateTime::parse_from_rfc3339(f),
                ) {
                    wo.duration_ms = (tf - ts).num_milliseconds().max(0);
                }
            }
        }
        wo.quality_score = compute_work_order_quality_score(
            &wo.status,
            wo.verify_passed,
            wo.diff_lines_added + wo.diff_lines_removed,
            wo.steps_taken,
            wo.max_steps,
            wo.tool_errors,
            !wo.files_hint.is_empty(),
        );
        db.update_work_order(&wo)?;
        updated += 1;
    }
    Ok(updated)
}

/// Pillar 6: Strictly bounded 1-round diff audit ("2ª Opinião") using either the free local GPU
/// or a cross-provider frontier CLI (`claude` / `codex` / `gemini`), strictly focused on real
/// runtime, logic, and security bugs (zero cosmetic nitpicks, zero infinite debate loops).
pub async fn audit_work_order_diff(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    wo_id: &str,
    reviewer: &str,
) -> Result<Value> {
    let wo = db
        .get_work_order(wo_id)?
        .ok_or_else(|| anyhow!("Work order {wo_id} não encontrado"))?;
    let diff = wo
        .git_diff
        .as_deref()
        .filter(|d| !d.trim().is_empty())
        .ok_or_else(|| anyhow!("Este Work Order não tem diff para auditar."))?;

    let mut reviewer_clean = match reviewer.trim().to_ascii_lowercase().as_str() {
        "claude" | "codex" | "gemini" => reviewer.trim().to_ascii_lowercase(),
        _ => "local".to_string(),
    };

    // C11-02 / H12-03 / H13-02: Bind outbound diff preparation to the VALIDATED worktree matching the recorded
    // snapshot (using read-only diff capture!) and force loopback-only if worktree snapshot identity cannot be
    // verified, is in-place/mutable, OR if the stored diff preview was truncated!
    let diff_was_truncated = diff.ends_with("\n…[truncated]");
    let context_root = if wo.use_worktree {
        match wo.worktree_path.as_deref() {
            Some(wt) if worktree_matches_work_order_snapshot(&wo, Path::new(wt)) => wt.to_string(),
            _ => String::new(),
        }
    } else {
        // In-place stored diffs cannot guarantee current working-tree files match the stored snapshot!
        String::new()
    };

    let (redacted_diff, redacted_extras, prep_must_stay_local) =
        crate::review::prepare_outbound_review_text(&context_root, diff, &[&wo.title, &wo.spec]);
    let must_stay_local = prep_must_stay_local || diff_was_truncated || context_root.is_empty();
    let safe_title = redacted_extras.first().map(String::as_str).unwrap_or(&wo.title);
    let safe_spec = redacted_extras.get(1).map(String::as_str).unwrap_or(&wo.spec);
    if must_stay_local {
        reviewer_clean = "local".to_string();
    }
    let total_diff_chars = redacted_diff.chars().count();
    // L14-05: Measure actual source chars covered BEFORE `truncate()` appends `…[truncated]`!
    let diff_chars_covered = total_diff_chars.min(7500);
    let clipped_diff = truncate(&redacted_diff, 7500);
    let diff_clipped_for_prompt = total_diff_chars > 7500 || diff_was_truncated;

    let prompt = format!(
        r#"You are a strict, pragmatic senior engineer performing a ONE-ROUND code diff audit.
Focus ONLY on real runtime bugs, logic flaws, broken scoping/concurrency, missing error handling, or security issues.
Do NOT comment on formatting, naming style, or cosmetic nitpicks.
Respond ONLY with valid JSON in Portuguese (pt-BR) matching:
{{"verdict":"clean|warnings|critical","summary":"1-2 frases objetivas","findings":[{{"severity":"critical|warning","file":"caminho","line":"linha ou trecho","issue":"problema concreto","fix":"como corrigir em 1 frase"}}]}}

Work Order: {}
Spec: {}
Verify Passed: {:?}

Unified Diff:
```diff
{}
```"#,
        safe_title,
        truncate(safe_spec, 1200),
        wo.verify_passed,
        clipped_diff
    );

    let t0 = Instant::now();
    let raw_reply = if reviewer_clean == "local" {
        let _ = must_stay_local;
        // F-H01: Local GPU work-order audit is explicitly local — ALWAYS enforce strict loopback-only
        // execution so private work-order specs and diffs NEVER leave the machine!
        let msgs = vec![
            json!({"role": "system", "content": "Responda estritamente em JSON válido, sem markdown fora do JSON."}),
            json!({"role": "user", "content": prompt}),
        ];
        let coder_cfg = cfg.local_engine.for_coder_role();
        let use_warm_magnitude = engine.should_defer_background_ollama().await
            && crate::config::LocalEngineConfig::is_magnitude_endpoint(&coder_cfg.endpoint)
            && !coder_cfg.model.trim().is_empty()
            && LocalEngineManager::is_loopback_endpoint(&coder_cfg.endpoint);
        let resp = if use_warm_magnitude {
            match engine
                .chat_loopback_only(&coder_cfg, &msgs, None, 0.1, 1400)
                .await
            {
                Ok(r) => r,
                Err(_) => {
                    engine
                        .chat_loopback_only(&cfg.local_engine, &msgs, None, 0.1, 1400)
                        .await?
                }
            }
        } else {
            engine
                .chat_loopback_only(&cfg.local_engine, &msgs, None, 0.1, 1400)
                .await?
        };
        resp.content
    } else {
        providers::run_subscription_cli(cfg, &reviewer_clean, &prompt, Some(&wo.repo_path)).await?
    };

    let parsed = extract_json_object(&raw_reply).unwrap_or_else(|| {
        json!({
            "verdict": "warnings",
            "summary": truncate(raw_reply.trim(), 320),
            "findings": []
        })
    });

    // M13-03: Never return an unconditional `clean` verdict when the diff was truncated or clipped at 7,500 chars!
    let raw_verdict = parsed.get("verdict").and_then(|v| v.as_str()).unwrap_or("warnings");
    let effective_verdict = if diff_clipped_for_prompt && raw_verdict == "clean" {
        "warnings"
    } else {
        raw_verdict
    };
    let raw_summary = parsed.get("summary").and_then(|v| v.as_str()).unwrap_or("Auditoria concluída.");
    let effective_summary = if diff_was_truncated {
        format!(
            "Cobertura parcial ({diff_chars_covered} chars analisados de prévia truncada) — {raw_summary}"
        )
    } else if diff_clipped_for_prompt {
        format!(
            "Cobertura parcial ({diff_chars_covered}/{total_diff_chars} chars analisados) — {raw_summary}"
        )
    } else {
        raw_summary.to_string()
    };

    let report = json!({
        "reviewer": reviewer_clean,
        "reviewer_model": if reviewer_clean == "local" { cfg.local_engine.model.clone() } else { reviewer_clean.clone() },
        "audited_at": Utc::now().to_rfc3339(),
        "duration_ms": t0.elapsed().as_millis() as u64,
        "verdict": effective_verdict,
        "summary": effective_summary,
        "partial_coverage": diff_clipped_for_prompt,
        "diff_chars_covered": diff_chars_covered,
        "diff_chars_total": if diff_was_truncated { Value::Null } else { json!(total_diff_chars) },
        "findings": parsed.get("findings").cloned().unwrap_or_else(|| json!([]))
    });

    // H12-05: Narrow audit-only DB write conditioned on unchanged status & diff so a late audit
    // can NEVER resurrect an invalidated verification certificate or overwrite concurrent Apply/Escalate!
    let report_json = serde_json::to_string(&report)?;
    let persisted = db.update_work_order_audit_report(
        &wo.id,
        &report_json,
        &wo.status,
        wo.git_diff.as_deref(),
    )?;
    if !persisted {
        return Err(anyhow!(
            "Auditoria descartada: o Work Order `{}` mudou de estado ou diff durante a análise.",
            wo.id
        ));
    }
    let _ = db.log_event(
        "audit",
        &reviewer_clean,
        &format!("Auditoria 1-rodada ({}): {}", reviewer_clean, wo.title),
        report["summary"].as_str().unwrap_or("Concluída"),
        0,
        0,
    );
    emit(tx, "work_order_updated", json!({"id": wo.id, "audited": true}));
    Ok(report)
}

fn extract_json_object(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        if v.is_object() {
            return Some(v);
        }
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end > start {
        serde_json::from_str::<Value>(&trimmed[start..=end]).ok().filter(|v| v.is_object())
    } else {
        None
    }
}

fn worker_tool_schemas() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "list_files",
                "description": "List files inside the workspace directory (ignoring .git, node_modules, target).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Optional relative subdirectory"},
                        "max_entries": {"type": "integer", "description": "Max files to return (default 80)"}
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "search_text",
                "description": "Search regex pattern across text files in the workspace.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "pattern": {"type": "string"},
                        "path": {"type": "string", "description": "Optional relative subdirectory"}
                    },
                    "required": ["pattern"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read a file with line numbers.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "start_line": {"type": "integer"},
                        "end_line": {"type": "integer"}
                    },
                    "required": ["path"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "replace_lines",
                "description": "Replace an inclusive 1-based line range [start_line..=end_line] in an existing file with new_text. Most reliable tool for editing existing files using line numbers returned by read_file. Do NOT include line-number prefixes in new_text.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "start_line": {"type": "integer", "description": "1-based first line to replace (inclusive)"},
                        "end_line": {"type": "integer", "description": "1-based last line to replace (inclusive)"},
                        "new_text": {"type": "string", "description": "Replacement lines (without line-number prefixes)"}
                    },
                    "required": ["path", "start_line", "end_line", "new_text"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "patch_file",
                "description": "Replace a unique snippet in an existing file (supports exact and whitespace-tolerant line matching).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "old_text": {"type": "string"},
                        "new_text": {"type": "string"}
                    },
                    "required": ["path", "old_text", "new_text"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "write_file",
                "description": "Create or overwrite a file inside the workspace.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "content": {"type": "string"}
                    },
                    "required": ["path", "content"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "run_verify",
                "description": "Run the work order's verification command (or a test/build/lint command) inside the workspace.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": {"type": "string", "description": "Optional override command"}
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "finish",
                "description": "Finish the work order and return a concise summary of changes and verification results.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "summary": {"type": "string"},
                        "ready_for_review": {"type": "boolean"}
                    },
                    "required": ["summary"]
                }
            }
        }),
    ]
}

fn execute_worker_tool(
    workspace: &Path,
    repo_root: &Path,
    name: &str,
    args: &Value,
    default_verify_cmd: Option<&str>,
) -> (bool, String) {
    execute_worker_tool_with_deadline(
        workspace,
        repo_root,
        name,
        args,
        default_verify_cmd,
        Instant::now() + Duration::from_secs(90),
    )
}

fn execute_worker_tool_with_deadline(
    workspace: &Path,
    repo_root: &Path,
    name: &str,
    args: &Value,
    default_verify_cmd: Option<&str>,
    verify_deadline: Instant,
) -> (bool, String) {
    match name {
        "list_files" => {
            let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let max_entries = args
                .get("max_entries")
                .and_then(|v| v.as_u64())
                .unwrap_or(80)
                .min(250) as usize;
            let canon_ws = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
            let root = match resolve_safe_path_with_repo(workspace, Some(repo_root), rel, false) {
                Ok(p) => p,
                Err(e) => return (false, e.to_string()),
            };
            let mut items = Vec::new();
            for entry in WalkDir::new(&root)
                .into_iter()
                .filter_entry(|e| {
                    e.depth() == 0
                        || !is_ignored_entry(e.file_name().to_string_lossy().as_ref())
                })
                .flatten()
            {
                if entry.file_type().is_file() {
                    if let Ok(stripped) = entry.path().strip_prefix(&canon_ws) {
                        items.push(stripped.to_string_lossy().replace('\\', "/"));
                    }
                    if items.len() >= max_entries {
                        break;
                    }
                }
            }
            if items.is_empty() {
                (true, "(no files found)".to_string())
            } else {
                (true, items.join("\n"))
            }
        }
        "search_text" => {
            let pattern = args.get("pattern").and_then(|v| v.as_str()).unwrap_or("");
            let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let re = match Regex::new(pattern) {
                Ok(r) => r,
                Err(e) => return (false, format!("Invalid regex: {e}")),
            };
            let canon_ws = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
            let root = match resolve_safe_path_with_repo(workspace, Some(repo_root), rel, false) {
                Ok(p) => p,
                Err(e) => return (false, e.to_string()),
            };
            let mut hits = Vec::new();
            for entry in WalkDir::new(&root)
                .into_iter()
                .filter_entry(|e| {
                    e.depth() == 0
                        || !is_ignored_entry(e.file_name().to_string_lossy().as_ref())
                })
                .flatten()
            {
                if !entry.file_type().is_file() {
                    continue;
                }
                if entry.metadata().map(|m| m.len() > 512_000).unwrap_or(true) {
                    continue;
                }
                let rel_file = entry
                    .path()
                    .strip_prefix(&canon_ws)
                    .unwrap_or(entry.path())
                    .to_string_lossy()
                    .replace('\\', "/");
                // H16-06: Route search_text strictly through opened-handle containment checks!
                if let Ok(Some(content)) =
                    read_file_contained_bounded(workspace, Some(repo_root), &rel_file, 512_000)
                {
                    for (idx, line) in content.lines().enumerate() {
                        if re.is_match(line) {
                            hits.push(format!("{}:{}: {}", rel_file, idx + 1, truncate(line.trim(), 160)));
                            if hits.len() >= 40 {
                                return (true, hits.join("\n"));
                            }
                        }
                    }
                }
            }
            if hits.is_empty() {
                (true, "(no matches)".to_string())
            } else {
                (true, hits.join("\n"))
            }
        }
        "read_file" => {
            let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or("").trim();
            if rel.is_empty() {
                return (false, "Missing required argument `path`".to_string());
            }
            // H16-06: Enforce opened-handle identity, link-count & containment on every read_file!
            let content = match read_file_contained_bounded_outcome(workspace, Some(repo_root), rel, 2 * 1024 * 1024) {
                Ok(ContainedReadOutcome::Text(c)) => c,
                Ok(ContainedReadOutcome::NotFound) => {
                    return (
                        false,
                        format!(
                            "File does not exist yet in workspace: {rel} (use write_file to create it, or list_files to check the exact path)"
                        ),
                    );
                }
                Ok(ContainedReadOutcome::Blocked) => {
                    return (
                        false,
                        format!("Blocked or unreadable file (binary, symlink/hardlink, or >2 MiB): {rel}"),
                    );
                }
                Err(e) => return (false, format!("Failed to read {rel}: {e}")),
            };
            let lines: Vec<&str> = content.lines().collect();
            let start = args
                .get("start_line")
                .and_then(|v| v.as_u64())
                .unwrap_or(1)
                .max(1) as usize;
            let end = args
                .get("end_line")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize)
                .unwrap_or((start + 349).min(lines.len()))
                .min(lines.len());
            if start > lines.len() {
                return (true, "(empty or beyond EOF)".to_string());
            }
            let out: Vec<String> = lines[start - 1..end]
                .iter()
                .enumerate()
                .map(|(i, l)| format!("{}: {}", start + i, l))
                .collect();
            (true, out.join("\n"))
        }
        "replace_lines" => {
            let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or("").trim();
            let start_line = args.get("start_line").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let end_line = args.get("end_line").and_then(|v| v.as_u64()).unwrap_or(start_line as u64) as usize;
            let new_text = args.get("new_text").and_then(|v| v.as_str()).unwrap_or("");
            if rel.is_empty() || start_line == 0 || end_line + 1 < start_line {
                return (
                    false,
                    "Invalid arguments: require non-empty `path` and 1-based `start_line` (use `end_line = start_line - 1` to insert without deleting)".to_string(),
                );
            }
            let path = match resolve_safe_path_with_repo(workspace, Some(repo_root), rel, false) {
                Ok(p) => p,
                Err(e) => return (false, e.to_string()),
            };
            // H16-06: Read through opened-handle containment before computing line replacements!
            let content = match read_file_contained_bounded_outcome(workspace, Some(repo_root), rel, 2 * 1024 * 1024) {
                Ok(ContainedReadOutcome::Text(c)) => c,
                Ok(ContainedReadOutcome::NotFound) => {
                    return (
                        false,
                        format!("File does not exist in workspace: {rel} (use write_file to create a new file)"),
                    );
                }
                Ok(ContainedReadOutcome::Blocked) => {
                    return (
                        false,
                        format!("Blocked or unreadable file (binary, symlink/hardlink, or >2 MiB): {rel}"),
                    );
                }
                Err(e) => return (false, format!("Failed to read {rel}: {e}")),
            };
            let uses_crlf = content.contains("\r\n");
            let ends_with_nl = content.ends_with('\n');
            let norm_content = content.replace("\r\n", "\n");
            let mut lines: Vec<String> = norm_content.lines().map(String::from).collect();
            let total_before = lines.len();
            if start_line > total_before + 1 {
                return (
                    false,
                    format!("start_line {start_line} exceeds EOF+1 ({}) in {rel}", total_before + 1),
                );
            }
            let cleaned_new = strip_read_file_line_prefixes(&new_text.replace("\r\n", "\n"));
            let replacement_lines: Vec<String> = if cleaned_new.is_empty() {
                Vec::new()
            } else {
                cleaned_new.lines().map(String::from).collect()
            };
            let rep_count = replacement_lines.len();
            let (removed_count, range_label) = if start_line == total_before + 1 || end_line < start_line {
                // Pure insert before `start_line` (or append at EOF when start_line == total_before + 1)
                let insert_at = (start_line - 1).min(lines.len());
                lines.splice(insert_at..insert_at, replacement_lines);
                (0usize, format!("inserted at L{start_line}"))
            } else {
                let clamped_end = end_line.min(total_before);
                lines.splice((start_line - 1)..clamped_end, replacement_lines);
                (clamped_end - start_line + 1, format!("L{start_line}..=L{clamped_end}"))
            };
            let total_after = lines.len();
            let mut updated = lines.join("\n");
            if ends_with_nl && !updated.ends_with('\n') {
                updated.push('\n');
            }
            if uses_crlf {
                updated = updated.replace('\n', "\r\n");
            }
            if updated == content {
                return (
                    false,
                    format!(
                        "NO-OP EDIT: `replace_lines` on {range_label} produced identical file content in {rel}. Inspect the actual error line and change the missing/broken lines (or use `write_file` if <= 250 lines)."
                    ),
                );
            }
            let preview_start = start_line.saturating_sub(3).max(1);
            let preview_end = (start_line + rep_count + 2).min(total_after);
            let preview: String = lines
                .get((preview_start - 1)..preview_end)
                .map(|slice| {
                    slice
                        .iter()
                        .enumerate()
                        .map(|(i, l)| format!("{}: {}", preview_start + i, l))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            match write_file_contained(workspace, &path, &updated) {
                Ok(_) => (
                    true,
                    format!(
                        "Updated {range_label} ({removed_count} -> {rep_count} lines; total {total_after}L) in {rel}\n--- Resulting lines {preview_start}..={preview_end} ---\n{preview}"
                    ),
                ),
                Err(e) => (false, format!("Failed to write {rel}: {e}")),
            }
        }
        "patch_file" => {
            let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or("").trim();
            let old_text = args.get("old_text").and_then(|v| v.as_str()).unwrap_or("");
            let new_text = args.get("new_text").and_then(|v| v.as_str()).unwrap_or("");
            if rel.is_empty() || old_text.is_empty() {
                return (
                    false,
                    "Missing required arguments `path` and non-empty `old_text`".to_string(),
                );
            }
            let path = match resolve_safe_path_with_repo(workspace, Some(repo_root), rel, false) {
                Ok(p) => p,
                Err(e) => return (false, e.to_string()),
            };
            // H16-06: Read through opened-handle containment before patching!
            let content = match read_file_contained_bounded_outcome(workspace, Some(repo_root), rel, 2 * 1024 * 1024) {
                Ok(ContainedReadOutcome::Text(c)) => c,
                Ok(ContainedReadOutcome::NotFound) => {
                    return (
                        false,
                        format!("File does not exist in workspace: {rel} (use write_file to create a new file)"),
                    );
                }
                Ok(ContainedReadOutcome::Blocked) => {
                    return (
                        false,
                        format!("Blocked or unreadable file (binary, symlink/hardlink, or >2 MiB): {rel}"),
                    );
                }
                Err(e) => return (false, format!("Failed to read {rel}: {e}")),
            };
            match apply_resilient_patch(&content, old_text, new_text, rel) {
                Ok((updated, mode_note)) => {
                    if updated == content {
                        return (
                            false,
                            format!("NO-OP EDIT: `patch_file` produced identical content in {rel}. Supply different `new_text`."),
                        );
                    }
                    match write_file_contained(workspace, &path, &updated) {
                        Ok(_) => (true, format!("Patched {rel} successfully ({mode_note})")),
                        Err(e) => (false, format!("Failed to write {rel}: {e}")),
                    }
                }
                Err(msg) => (false, msg),
            }
        }
        "write_file" => {
            let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or("").trim();
            let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
            if rel.is_empty() {
                return (false, "Missing required argument `path`".to_string());
            }
            let path = match resolve_safe_path_with_repo(workspace, Some(repo_root), rel, true) {
                Ok(p) => p,
                Err(e) => return (false, e.to_string()),
            };
            match write_file_contained(workspace, &path, content) {
                Ok(_) => (true, format!("Wrote {} bytes to {rel}", content.len())),
                Err(e) => (false, format!("Failed to write {rel}: {e}")),
            }
        }
        "run_verify" => {
            let override_cmd = args
                .get("command")
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty());
            let default_cmd = default_verify_cmd.map(|s| s.trim()).filter(|s| !s.is_empty());
            match (default_cmd, override_cmd) {
                (Some(expected), Some(ov)) if ov != expected => (
                    false,
                    format!(
                        "Override rejected: configured verify_cmd is `{expected}`. Omit `command` to run official verification."
                    ),
                ),
                (Some(expected), _) => {
                    run_shell_in_dir_with_deadline(workspace, Some(repo_root), expected, verify_deadline)
                }
                (None, Some(ov)) => {
                    run_shell_in_dir_with_deadline(workspace, Some(repo_root), ov, verify_deadline)
                }
                (None, None) => (false, "No verification command configured".to_string()),
            }
        }
        "finish" => {
            let summary = args
                .get("summary")
                .and_then(|v| v.as_str())
                .unwrap_or("Done");
            (true, summary.to_string())
        }
        other => (false, format!("Unknown tool: {other}")),
    }
}

/// Generates a readable work-order title whenever the caller omits `title` or sends the generic
/// `"Offloaded Task"` placeholder. Reused across MCP & HTTP dispatchers.
pub fn derive_work_order_title(raw_title: &str, files_hint: &[String], spec: &str) -> String {
    let trimmed = raw_title.trim();
    if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("offloaded task") {
        return trimmed.to_string();
    }
    let first_line = spec
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let clean_spec = first_line
        .trim_start_matches(|c: char| matches!(c, '#' | '*' | '-' | '>' | '`' | ' '))
        .trim();
    let lower = clean_spec.to_ascii_lowercase();
    let verb = if lower.starts_with("create ") || lower.starts_with("criar ") {
        if lower.starts_with("criar ") { "Criar" } else { "Create" }
    } else if lower.starts_with("add ") || lower.starts_with("adicionar ") {
        if lower.starts_with("adicionar ") { "Adicionar" } else { "Add" }
    } else if lower.starts_with("fix ") || lower.starts_with("corrigir ") {
        if lower.starts_with("corrigir ") { "Corrigir" } else { "Fix" }
    } else if lower.starts_with("write ") || lower.starts_with("escrever ") {
        if lower.starts_with("escrever ") { "Escrever" } else { "Write" }
    } else if lower.starts_with("refactor ") || lower.starts_with("refatorar ") {
        if lower.starts_with("refatorar ") { "Refatorar" } else { "Refactor" }
    } else if lower.starts_with("implement ") || lower.starts_with("implementar ") {
        if lower.starts_with("implementar ") { "Implementar" } else { "Implement" }
    } else if lower.starts_with("test ") || lower.starts_with("testar ") {
        if lower.starts_with("testar ") { "Testar" } else { "Test" }
    } else {
        "Update"
    };
    if let Some(first_file) = files_hint.iter().map(|s| s.trim()).find(|s| !s.is_empty()) {
        let extra = if files_hint.len() > 1 {
            format!(" (+{})", files_hint.len() - 1)
        } else {
            String::new()
        };
        return format!("{verb} {first_file}{extra}");
    }
    if !clean_spec.is_empty() {
        let mut out: String = clean_spec.chars().take(67).collect();
        if clean_spec.chars().count() > 67 {
            out.push('…');
        }
        return out;
    }
    "Local task".to_string()
}

/// Extracts up to 2 contained ±8-line source snippets around `file:line` citations in failed
/// `run_verify` output (Godot `res://path:line`, Python `File "path", line N`, standard `path:line`)
/// so small local models jump straight to the failing line instead of wandering unrelated code.
fn extract_verify_error_context_snippet(
    workspace: &Path,
    repo_root: Option<&Path>,
    verify_output: &str,
    files_hint: &[String],
) -> Option<String> {
    let mut sites: Vec<(String, usize)> = Vec::new();
    let push_site = |sites: &mut Vec<(String, usize)>, raw_path: &str, line_str: &str| {
        if sites.len() >= 2 {
            return;
        }
        let Ok(line_no) = line_str.trim().parse::<usize>() else {
            return;
        };
        if line_no == 0 {
            return;
        }
        let mut p = raw_path
            .trim()
            .trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | ')' | '[' | ']' | ',' | ';'));
        if let Some(stripped) = p.strip_prefix("res://") {
            p = stripped;
        }
        let p_norm = p.replace('\\', "/");
        if p_norm.is_empty()
            || p_norm.contains("://")
            || p_norm.starts_with('/')
            || p_norm.contains("..")
            || p_norm.contains(' ')
        {
            return;
        }
        if !p_norm.contains('.') {
            return;
        }
        if !sites.iter().any(|(ep, el)| ep == &p_norm && *el == line_no) {
            sites.push((p_norm, line_no));
        }
    };

    for raw_line in verify_output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        // Python style: File "path/to/file.py", line 42
        if let Some(fi) = line.find("File \"") {
            let after = &line[fi + 6..];
            if let Some(endq) = after.find('"') {
                let fpath = &after[..endq];
                let tail = &after[endq + 1..];
                if let Some(li) = tail.find("line ") {
                    let digits: String = tail[li + 5..]
                        .chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect();
                    if !digits.is_empty() {
                        push_site(&mut sites, fpath, &digits);
                    }
                }
            }
        }
        // Godot res://path:line and generic path:line(:col) tokens
        for tok in line.split_whitespace() {
            let cleaned = tok.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | '"' | '\''));
            let target = cleaned.strip_prefix("res://").unwrap_or(cleaned);
            if target.contains("://") || target.starts_with("exit=") {
                continue;
            }
            if let Some((path_part, rest)) = target.split_once(':') {
                let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                if !digits.is_empty() && path_part.contains('.') {
                    let looks_like_drive = path_part.len() == 1 && path_part.as_bytes()[0].is_ascii_alphabetic();
                    if !looks_like_drive {
                        push_site(&mut sites, path_part, &digits);
                    }
                }
            }
        }
        if sites.len() >= 2 {
            break;
        }
    }

    // If bare basename matched `files_hint`, prefer hint's relative path when reading fails.
    let mut rendered = String::new();
    for (raw_rel, line_no) in sites {
        let mut candidates = vec![raw_rel.clone()];
        for h in files_hint {
            let hn = h.replace('\\', "/");
            if hn.ends_with(&format!("/{raw_rel}")) || hn == raw_rel {
                candidates.push(hn);
            }
        }
        let mut loaded: Option<(String, String)> = None;
        for cand in candidates {
            if let Ok(Some(text)) = read_file_contained_bounded(workspace, repo_root, &cand, 256 * 1024) {
                loaded = Some((cand, text));
                break;
            }
        }
        let Some((resolved_path, text)) = loaded else {
            continue;
        };
        let lines: Vec<&str> = text.lines().collect();
        if lines.is_empty() {
            continue;
        }
        let start = line_no.saturating_sub(8).max(1);
        let end = (line_no + 8).min(lines.len());
        if start > end {
            continue;
        }
        let mut block = format!("[{resolved_path}:{line_no}]\n");
        for ln in start..=end {
            let marker = if ln == line_no { ">>>" } else { "   " };
            let txt = lines[ln - 1];
            block.push_str(&format!("{marker} {ln}: {txt}\n"));
        }
        if rendered.len() + block.len() > 1600 {
            let rem = 1600usize.saturating_sub(rendered.len());
            if rem > 40 {
                let trunc: String = block.chars().take(rem).collect();
                rendered.push_str(&trunc);
            }
            break;
        }
        rendered.push_str(&block);
    }
    if rendered.trim().is_empty() {
        None
    } else {
        Some(rendered)
    }
}

/// M19-03: Typed verification runner for mid-loop `run_verify` preserving timeout/spawn/infra provenance!
fn execute_run_verify_typed(
    workspace: &Path,
    repo_root: &Path,
    args: &Value,
    default_verify_cmd: Option<&str>,
    verify_deadline: Instant,
) -> ShellRunOutcome {
    let override_cmd = args
        .get("command")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let default_cmd = default_verify_cmd.map(|s| s.trim()).filter(|s| !s.is_empty());
    let run_with_win_py_fallback = |cmd_str: &str| -> ShellRunOutcome {
        let out = run_shell_in_dir_with_deadline_typed(workspace, Some(repo_root), cmd_str, verify_deadline);
        let lower = cmd_str.to_ascii_lowercase();
        let py_rest = if lower.starts_with("python3 ") {
            Some(&cmd_str[8..])
        } else if lower.starts_with("python ") {
            Some(&cmd_str[7..])
        } else if lower.starts_with("py ") {
            Some(&cmd_str[3..])
        } else {
            None
        };
        if !out.ok && is_command_not_found_output(&out.output) {
            if let Some(rest) = py_rest {
                if let Some(py_path) = resolve_python_executable(workspace) {
                    let resolved_cmd = format!("\"{}\" {}", py_path.display(), rest);
                    let py_out = run_shell_in_dir_with_deadline_typed(
                        workspace,
                        Some(repo_root),
                        &resolved_cmd,
                        verify_deadline,
                    );
                    if py_out.ok || !is_command_not_found_output(&py_out.output) {
                        return py_out;
                    }
                }
                if crate::config::which_binary("uv").is_some() {
                    let uv_cmd = format!("uv run --no-project python {rest}");
                    let uv_out = run_shell_in_dir_with_deadline_typed(
                        workspace,
                        Some(repo_root),
                        &uv_cmd,
                        verify_deadline,
                    );
                    if uv_out.ok || !is_command_not_found_output(&uv_out.output) {
                        return uv_out;
                    }
                }
                let mut miss = out;
                miss.infra_error = true;
                miss.output = format!(
                    "Python runtime not found on this host (checked .venv, PATH, uv, and standard installs).\n{}",
                    miss.output
                );
                return miss;
            }
        }
        out
    };
    match (default_cmd, override_cmd) {
        (Some(expected), Some(ov)) if ov != expected => ShellRunOutcome {
            ok: false,
            output: format!(
                "Override rejected: configured verify_cmd is `{expected}`. Omit `command` to run official verification."
            ),
            timed_out: false,
            infra_error: false,
        },
        (Some(expected), _) => run_with_win_py_fallback(expected),
        (None, Some(ov)) => run_with_win_py_fallback(ov),
        (None, None) => ShellRunOutcome {
            ok: false,
            output: "No verification command configured".to_string(),
            timed_out: false,
            infra_error: false,
        },
    }
}

pub fn run_shell_in_dir(dir: &Path, command: &str) -> (bool, String) {
    run_shell_in_dir_with_repo(dir, None, command)
}

pub fn run_shell_in_dir_with_repo(
    dir: &Path,
    repo_root: Option<&Path>,
    command: &str,
) -> (bool, String) {
    run_shell_in_dir_with_deadline(
        dir,
        repo_root,
        command,
        Instant::now() + Duration::from_secs(90),
    )
}

/// M18-01: Typed verification shell outcome so callers distinguish timeouts/spawn/wait infra
/// failures from normal non-zero exit codes (test/lint quality failures).
#[derive(Debug, Clone)]
pub struct ShellRunOutcome {
    pub ok: bool,
    pub output: String,
    pub timed_out: bool,
    pub infra_error: bool,
}

/// H16-01: Executes a verification shell command strictly bounded by an absolute `deadline: Instant`
/// (recomputed before EVERY wait, pipe drain, and process-tree cleanup — never restarting the clock!).
pub fn run_shell_in_dir_with_deadline(
    dir: &Path,
    repo_root: Option<&Path>,
    command: &str,
    deadline: Instant,
) -> (bool, String) {
    let res = run_shell_in_dir_with_deadline_typed(dir, repo_root, command, deadline);
    (res.ok, res.output)
}

pub fn run_shell_in_dir_with_deadline_typed(
    dir: &Path,
    repo_root: Option<&Path>,
    command: &str,
    deadline: Instant,
) -> ShellRunOutcome {
    let now = Instant::now();
    let effective_deadline = deadline.min(now + Duration::from_secs(90));
    if now >= effective_deadline {
        return ShellRunOutcome {
            ok: false,
            output: "SLA local atingido antes da execução da verificação.".to_string(),
            timed_out: true,
            infra_error: true,
        };
    }
    let mut cmd = if cfg!(windows) {
        if let Some(pwsh) = crate::config::which_binary("pwsh") {
            let mut c = Command::new(pwsh);
            c.args(["-NoProfile", "-NonInteractive", "-Command", command]);
            c
        } else {
            let mut c = Command::new("cmd");
            c.args(["/C", command]);
            c
        }
    } else {
        let mut c = Command::new("sh");
        c.args(["-lc", command]);
        c
    };
    cmd.current_dir(dir);
    cmd.env("VITEST_MAX_WORKERS", "2");
    cmd.env("VITEST_MIN_WORKERS", "1");
    cmd.env("JEST_WORKERS", "2");
    cmd.env("UV_THREADPOOL_SIZE", "2");
    if std::env::var_os("NODE_OPTIONS").is_none() {
        cmd.env("NODE_OPTIONS", "--max-old-space-size=2048");
    }
    if let Some(root) = repo_root {
        if root != dir && root.join("Cargo.toml").is_file() && std::env::var_os("CARGO_TARGET_DIR").is_none() {
            cmd.env("CARGO_TARGET_DIR", root.join("target"));
        }
    }
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    // H17-01: Place verify child in its own Unix process group so timeout termination reliably
    // kills all spawned descendants (`-pgid`) instead of only the immediate shell!
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let started = Instant::now();
    // H17-01: Reserve cleanup time strictly INSIDE `effective_deadline` so process-tree termination
    // and pipe draining NEVER overshoot the caller's absolute deadline!
    let total_budget = effective_deadline.saturating_duration_since(started);
    let cleanup_reserve = (total_budget / 3).min(Duration::from_millis(350));
    let wait_deadline = effective_deadline
        .checked_sub(cleanup_reserve)
        .filter(|&d| d > started)
        .unwrap_or(started);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return ShellRunOutcome {
                ok: false,
                output: format!("Command execution error: {e}"),
                timed_out: false,
                infra_error: true,
            };
        }
    };
    let pid = child.id();

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let (out_tx, out_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let (err_tx, err_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = Vec::new();
        if let Some(r) = stdout_pipe {
            let _ = r.take(512 * 1024).read_to_end(&mut buf);
        }
        let _ = out_tx.send(buf);
    });
    std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = Vec::new();
        if let Some(r) = stderr_pipe {
            let _ = r.take(512 * 1024).read_to_end(&mut buf);
        }
        let _ = err_tx.send(buf);
    });

    // Poll strictly against `wait_deadline` (reserving cleanup budget inside `effective_deadline`)!
    let mut timed_out = false;
    let exit_status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                let rem = wait_deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    timed_out = true;
                    kill_process_tree(pid, &mut child, effective_deadline);
                    break Err(format!(
                        "verify_cmd timed out after {:.1}s (absolute SLA deadline) and its process tree was terminated to protect host RAM.",
                        started.elapsed().as_secs_f32()
                    ));
                }
                std::thread::sleep(rem.min(Duration::from_millis(40)));
            }
            Err(e) => {
                kill_process_tree(pid, &mut child, effective_deadline);
                break Err(format!("Command wait error: {e}"));
            }
        }
    };

    if timed_out {
        return ShellRunOutcome {
            ok: false,
            output: exit_status.unwrap_err(),
            timed_out: true,
            infra_error: true,
        };
    }
    // H16-01 + H17-01: Recompute exact remaining deadline budget BEFORE EACH pipe drain (zero overshoot!)
    let rem_out = effective_deadline.saturating_duration_since(Instant::now());
    let stdout_bytes = if rem_out.is_zero() {
        out_rx.try_recv().unwrap_or_default()
    } else {
        out_rx.recv_timeout(rem_out.min(Duration::from_millis(250))).unwrap_or_default()
    };
    let rem_err = effective_deadline.saturating_duration_since(Instant::now());
    let stderr_bytes = if rem_err.is_zero() {
        err_rx.try_recv().unwrap_or_default()
    } else {
        err_rx.recv_timeout(rem_err.min(Duration::from_millis(250))).unwrap_or_default()
    };
    match exit_status {
        Ok(status) => {
            let stdout = String::from_utf8_lossy(&stdout_bytes);
            let stderr = String::from_utf8_lossy(&stderr_bytes);
            let combined = format!(
                "exit={} ({:.1}s)\n{}{}",
                status.code().unwrap_or(-1),
                started.elapsed().as_secs_f32(),
                stdout,
                if stderr.trim().is_empty() {
                    String::new()
                } else {
                    format!("\n--- STDERR ---\n{stderr}")
                }
            );
            ShellRunOutcome {
                ok: status.success(),
                output: truncate(&combined, 12000),
                timed_out: false,
                infra_error: false,
            }
        }
        Err(msg) => ShellRunOutcome {
            ok: false,
            output: msg,
            timed_out: false,
            infra_error: true,
        },
    }
}

/// H16-01 + H17-01: Strictly deadline-bounded process-tree termination (Unix kills `-pgid` process
/// group via `SIGKILL`, Windows runs deadline-bounded `taskkill /T /F`; NEVER exceeds `cleanup_deadline`!).
fn kill_process_tree(pid: u32, child: &mut std::process::Child, cleanup_deadline: Instant) {
    #[cfg(unix)]
    {
        if pid > 0 && pid <= i32::MAX as u32 {
            unsafe {
                let _ = libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
        }
    }
    #[cfg(windows)]
    {
        if Instant::now() < cleanup_deadline {
            if let Ok(mut tk) = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                while Instant::now() < cleanup_deadline {
                    match tk.try_wait() {
                        Ok(Some(_)) | Err(_) => break,
                        Ok(None) => {
                            let rem = cleanup_deadline.saturating_duration_since(Instant::now());
                            if rem.is_zero() {
                                break;
                            }
                            std::thread::sleep(rem.min(Duration::from_millis(15)));
                        }
                    }
                }
                let _ = tk.kill();
                let _ = tk.try_wait();
            }
        }
    }
    let _ = child.kill();
    while Instant::now() < cleanup_deadline {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) => {
                let rem = cleanup_deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                std::thread::sleep(rem.min(Duration::from_millis(15)));
            }
        }
    }
}

/// H17-02 + C17-CL-H01: Complete certified peer in-place snapshot reconciling declared `files_hint`
/// WITH full NUL-delimited Git dirty discovery (`-z -uall`, fail-closed on Git error or cap overflow)
/// and binary-safe opened-handle content hashing.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PeerInPlaceCertSnapshot {
    scope: Vec<String>,
    digest: String,
}

fn capture_peer_in_place_snapshot(
    workspace: &Path,
    files_hint: &[String],
    is_git: bool,
) -> Result<PeerInPlaceCertSnapshot> {
    // H18-02: Separate user/LLM hint normalization from Git-discovered path handling!
    // Hints may normalize separators/whitespace, whereas discovered Git `-z` paths MUST retain
    // their exact verbatim bytes (including leading/trailing spaces and backslashes) so a dirty
    // file like ` a.ts` can NEVER collide with or be certified against `a.ts`.
    let mut scope_set: HashSet<String> = files_hint
        .iter()
        .map(|s| s.trim().replace('\\', "/").trim_start_matches("./").to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if is_git {
        // Always reconcile hints with the full observed dirty set (fail-closed on Git error,
        // non-UTF8 path, or >4,096 files!)
        let dirty = crate::config::collect_git_dirty_paths_z(workspace, 4096)?;
        for d in dirty {
            if !d.is_empty() {
                scope_set.insert(d);
            }
        }
    }
    if scope_set.is_empty() {
        anyhow::bail!("Nenhum arquivo alterado ou declarado para certificação in-place do peer.");
    }
    let digest = compute_touched_files_digest(workspace, &scope_set).ok_or_else(|| {
        anyhow!("Falha ao calcular digest contido dos arquivos in-place do peer (symlink/hardlink/limite excedido).")
    })?;
    let mut scope: Vec<String> = scope_set.into_iter().collect();
    scope.sort();
    Ok(PeerInPlaceCertSnapshot { scope, digest })
}

/// H18-02: Resolves a verbatim relative path strictly inside `workspace` WITHOUT trimming whitespace
/// or rewriting backslashes, preserving exact filesystem identity for Git-discovered paths like `" a.ts"`.
fn resolve_safe_path_verbatim(workspace: &Path, rel: &str, allow_new: bool) -> Result<PathBuf> {
    let canon_root = std::fs::canonicalize(workspace)
        .with_context(|| format!("Workspace not readable: {}", workspace.display()))?;
    if rel.is_empty() {
        return Err(anyhow!("Empty relative path is forbidden inside worker sandbox"));
    }
    if rel == "." {
        return Ok(canon_root);
    }
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return Err(anyhow!("Absolute paths are forbidden inside worker sandbox"));
    }
    walk_safe_relative_components(&canon_root, rel_path, allow_new)
}

/// Resolves a file path strictly inside `workspace`. If the local LLM passes an absolute path
/// pointing inside `workspace` or the original `repo_root` (common when specs cite full paths),
/// strips that prefix cleanly instead of rejecting and wasting agent steps, while still blocking
/// any path outside the sandbox or containing `..`.
fn resolve_safe_path_with_repo(
    workspace: &Path,
    repo_root: Option<&Path>,
    rel: &str,
    allow_new: bool,
) -> Result<PathBuf> {
    let canon_root = std::fs::canonicalize(workspace)
        .with_context(|| format!("Workspace not readable: {}", workspace.display()))?;
    let trimmed = rel.trim();
    if trimmed.is_empty() || trimmed == "." {
        return Ok(canon_root);
    }

    let normalized_rel = strip_allowed_abs_prefix(trimmed, workspace, &canon_root, repo_root);
    let rel_path = Path::new(&normalized_rel);
    if rel_path.is_absolute() {
        return Err(anyhow!("Absolute paths are forbidden inside worker sandbox"));
    }
    walk_safe_relative_components(&canon_root, rel_path, allow_new)
}

fn walk_safe_relative_components(
    canon_root: &Path,
    rel_path: &Path,
    allow_new: bool,
) -> Result<PathBuf> {
    for comp in rel_path.components() {
        if matches!(comp, std::path::Component::ParentDir) {
            return Err(anyhow!("Parent traversal (..) forbidden inside worker sandbox"));
        }
    }
    // H11-01 / H12-04: Walk EVERY path component from `canon_root` forward using `symlink_metadata()`
    // so symlinks, Windows NTFS junctions/reparse points, AND dangling links (where `.exists()` is false!)
    // are strictly rejected BEFORE any file read or write!
    let mut cur = canon_root.to_path_buf();
    for comp in rel_path.components() {
        match comp {
            std::path::Component::CurDir => continue,
            std::path::Component::Normal(seg) => {
                if is_windows_reserved_name(seg) {
                    return Err(anyhow!(
                        "Reserved device filename `{}` is forbidden inside worker sandbox",
                        seg.to_string_lossy()
                    ));
                }
                cur.push(seg);
                match std::fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if is_symlink_or_reparse(&meta) {
                            return Err(anyhow!(
                                "Symlink/reparse point `{}` is forbidden inside worker sandbox",
                                cur.display()
                            ));
                        }
                        let canon = std::fs::canonicalize(&cur)?;
                        if !canon.starts_with(canon_root) {
                            return Err(anyhow!("Resolved path escapes workspace sandbox"));
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        // Missing segment — allowed when creating new paths, and because every prior
                        // component was verified non-symlink & inside `canon_root`, containment holds.
                        continue;
                    }
                    Err(e) => {
                        return Err(anyhow!("Cannot inspect path `{}`: {e}", cur.display()));
                    }
                }
            }
            _ => {
                return Err(anyhow!("Unsupported path component inside worker sandbox"));
            }
        }
    }
    if cur.exists() {
        let canon = std::fs::canonicalize(&cur)?;
        if !canon.starts_with(canon_root) {
            return Err(anyhow!("Resolved path escapes workspace sandbox"));
        }
        return Ok(canon);
    }
    if !allow_new {
        return Ok(cur);
    }
    Ok(cur)
}

fn is_windows_reserved_name(seg: &std::ffi::OsStr) -> bool {
    let raw = seg.to_string_lossy();
    // C13-L-02: On Windows, trailing dots/spaces and DOS device names are invalid/special;
    // keep the check Windows-scoped (or cross-platform portable for reserved base names).
    #[cfg(windows)]
    {
        if raw.ends_with('.') || raw.ends_with(' ') {
            return true;
        }
    }
    let base = raw
        .trim_end_matches(['.', ' '])
        .split('.')
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    matches!(
        base.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// M15-05: Authoritative single completeness predicate shared across the mid-loop finish gate,
/// auto-finish gate, and final work-order completion check!
fn files_hint_is_incomplete(
    files_hint: &[String],
    missing_all: &[String],
    missing_tests: &[String],
) -> bool {
    !missing_tests.is_empty()
        || (files_hint.len() <= 3 && !missing_all.is_empty())
        || (files_hint.len() > 3 && missing_all.len() * 2 > files_hint.len())
}

/// L17-01: Splits sentences/lines while preserving internal dots in filenames/versions (e.g. `math.mjs`, `v1.2.3`).
fn split_sentences_preserving_filenames(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        let is_break = if b == b'\n' || b == b'!' || b == b'?' {
            true
        } else if b == b'.' {
            let prev_alnum = i > 0 && bytes[i - 1].is_ascii_alphanumeric();
            let next_alnum = i + 1 < bytes.len() && bytes[i + 1].is_ascii_alphanumeric();
            !(prev_alnum && next_alnum)
        } else {
            false
        };
        if is_break {
            if i > start {
                out.push(&text[start..i]);
            }
            start = i + 1;
        }
        i += 1;
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// Cycle 16 + L16-01 + L17-01: Detects BOTH multi-paragraph THOUGHT spam AND short single-paragraph
/// sentence/line repetition loops (>= 3 repeated clauses/lines of >= 18 chars, preserving filenames like `math.mjs`)!
fn is_degenerate_repetition(text: &str) -> bool {
    if text.len() < 48 {
        return false;
    }
    if text.matches("THOUGHT:").count() >= 3 {
        return true;
    }
    let mut para_counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for para in text.split("\n\n").map(str::trim).filter(|p| p.len() >= 40) {
        let key = &para[..para.floor_char_boundary(96)];
        let c = para_counts.entry(key).or_insert(0);
        *c += 1;
        if *c >= 3 {
            return true;
        }
    }
    // Single-paragraph / short-sentence loop check (e.g. "I will patch math.mjs now. " repeated 3+ times)
    let mut sent_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for seg in split_sentences_preserving_filenames(text) {
        let norm: String = seg.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase();
        if norm.len() >= 18 {
            let key = norm[..norm.floor_char_boundary(72)].to_string();
            let c = sent_counts.entry(key).or_insert(0);
            *c += 1;
            if *c >= 3 {
                return true;
            }
        }
    }
    false
}

/// Sanitizes worker summaries so degenerate `THOUGHT:` loops never pollute SQLite or Studio UI.
fn sanitize_worker_summary(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "Local worker completed turn.".to_string();
    }
    if is_degenerate_repetition(trimmed) {
        let first = trimmed
            .split("\n\n")
            .map(str::trim)
            .find(|p| !p.is_empty())
            .unwrap_or(trimmed);
        return format!(
            "{} [repetitive local-model output trimmed]",
            truncate(first, 320)
        );
    }
    truncate(trimmed, 900)
}

/// C15-02 + H15-04: Win32 opened-handle identity, link-count, and final resolved path verification
/// via kernel32 FFI (`GetFileInformationByHandle` + `GetFinalPathNameByHandleW`), preventing NTFS
/// hard-link truncation escapes and concurrent path-swap TOCTOU races without external crates.
#[cfg(windows)]
mod win_handle {
    use std::ffi::OsString;
    use std::fs::File;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const std::ffi::c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut std::ffi::c_void,
        ) -> *mut std::ffi::c_void;
        fn CloseHandle(h_object: *mut std::ffi::c_void) -> i32;
        fn GetFileInformationByHandle(
            h_file: *mut std::ffi::c_void,
            lp_file_information: *mut ByHandleFileInformation,
        ) -> i32;
        fn GetFinalPathNameByHandleW(
            h_file: *mut std::ffi::c_void,
            lpsz_file_path: *mut u16,
            cch_file_path: u32,
            dw_flags: u32,
        ) -> u32;
    }

    pub fn inspect_dir_identity(dir: &std::path::Path) -> anyhow::Result<(u32, u64)> {
        use std::os::windows::ffi::OsStrExt;
        struct RawHandleGuard(*mut std::ffi::c_void);
        impl Drop for RawHandleGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
        const FILE_SHARE_ALL: u32 = 0x1 | 0x2 | 0x4;
        const OPEN_EXISTING: u32 = 3;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let invalid = (-1isize) as *mut std::ffi::c_void;

        let wide: Vec<u16> = dir
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                0,
                FILE_SHARE_ALL,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if handle == invalid {
            return Err(anyhow::anyhow!(
                "Falha ao abrir identidade de filesystem para `{}`: {}",
                dir.display(),
                std::io::Error::last_os_error()
            ));
        }
        let _guard = RawHandleGuard(handle);
        let mut info = ByHandleFileInformation::default();
        let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
        if ok == 0 {
            return Err(anyhow::anyhow!(
                "GetFileInformationByHandle falhou para `{}`: {}",
                dir.display(),
                std::io::Error::last_os_error()
            ));
        }
        let file_index = ((info.file_index_high as u64) << 32) | (info.file_index_low as u64);
        Ok((info.volume_serial_number, file_index))
    }

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
    const FILE_NAME_NORMALIZED: u32 = 0x0;

    #[derive(Debug, Clone)]
    pub struct HandleIdentity {
        pub volume_serial: u32,
        pub file_index_high: u32,
        pub file_index_low: u32,
        pub number_of_links: u32,
        pub final_path: PathBuf,
    }

    pub fn inspect_handle(file: &File) -> anyhow::Result<HandleIdentity> {
        let raw = file.as_raw_handle();
        let mut info = ByHandleFileInformation::default();
        let ok = unsafe { GetFileInformationByHandle(raw, &mut info) };
        if ok == 0 {
            return Err(anyhow::anyhow!(
                "GetFileInformationByHandle failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        if (info.file_attributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) != 0 {
            return Err(anyhow::anyhow!(
                "Opened handle is a reparse point or directory (attr=0x{:x})",
                info.file_attributes
            ));
        }
        let needed = unsafe {
            GetFinalPathNameByHandleW(raw, std::ptr::null_mut(), 0, FILE_NAME_NORMALIZED)
        };
        if needed == 0 || needed > 32_768 {
            return Err(anyhow::anyhow!(
                "GetFinalPathNameByHandleW size query failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut buf = vec![0u16; needed as usize];
        let written = unsafe {
            GetFinalPathNameByHandleW(raw, buf.as_mut_ptr(), buf.len() as u32, FILE_NAME_NORMALIZED)
        };
        if written == 0 || (written as usize) >= buf.len() {
            return Err(anyhow::anyhow!(
                "GetFinalPathNameByHandleW read failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        buf.truncate(written as usize);
        let final_path = PathBuf::from(OsString::from_wide(&buf));
        Ok(HandleIdentity {
            volume_serial: info.volume_serial_number,
            file_index_high: info.file_index_high,
            file_index_low: info.file_index_low,
            number_of_links: info.number_of_links,
            final_path,
        })
    }

    pub fn handle_in_root(final_path: &Path, canon_root: &Path) -> bool {
        let norm = |p: &Path| -> String {
            let s = p.to_string_lossy().replace('/', "\\");
            let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
            stripped.trim_end_matches('\\').to_ascii_lowercase()
        };
        let fp = norm(final_path);
        let rp = norm(canon_root);
        fp == rp || fp.starts_with(&format!("{rp}\\"))
    }
}

fn is_command_not_found_output(output: &str) -> bool {
    let low = output.to_ascii_lowercase();
    low.contains("is not recognized as a name of a cmdlet")
        || low.contains("is not recognized as an internal or external command")
        || low.contains("command not found")
        || low.contains("exit=127")
        || (low.contains("no such file or directory") && low.contains("spawn"))
}

/// Distinguishes a genuinely absent path (`NotFound`) from security/format blocks
/// (symlink/reparse, hardlink, outside containment, binary/NUL, non-UTF8, or size cap).
#[derive(Debug)]
enum ContainedFileOutcome {
    File(std::fs::File),
    NotFound,
    Blocked,
}

#[derive(Debug)]
enum ContainedReadOutcome {
    Text(String),
    NotFound,
    Blocked,
}

fn open_contained_file_outcome(
    workspace: &Path,
    repo_root: Option<&Path>,
    raw_path: &str,
    verbatim: bool,
) -> Result<ContainedFileOutcome> {
    let path = if verbatim {
        resolve_safe_path_verbatim(workspace, raw_path, false)?
    } else {
        resolve_safe_path_with_repo(workspace, repo_root, raw_path, false)?
    };
    let canon_root = std::fs::canonicalize(workspace)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = match opts.open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ContainedFileOutcome::NotFound);
        }
        Err(_) => return Ok(ContainedFileOutcome::Blocked),
    };
    let hmeta = file.metadata()?;
    if !hmeta.is_file() || is_symlink_or_reparse(&hmeta) {
        return Ok(ContainedFileOutcome::Blocked);
    }
    let pmeta = std::fs::symlink_metadata(&path)?;
    if is_symlink_or_reparse(&pmeta) {
        return Ok(ContainedFileOutcome::Blocked);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if hmeta.dev() != pmeta.dev() || hmeta.ino() != pmeta.ino() || hmeta.nlink() > 1 {
            return Ok(ContainedFileOutcome::Blocked);
        }
        let canon = std::fs::canonicalize(&path)?;
        if !canon.starts_with(&canon_root) {
            return Ok(ContainedFileOutcome::Blocked);
        }
    }
    #[cfg(windows)]
    {
        let Ok(hid) = win_handle::inspect_handle(&file) else {
            return Ok(ContainedFileOutcome::Blocked);
        };
        if hid.number_of_links > 1 || !win_handle::handle_in_root(&hid.final_path, &canon_root) {
            return Ok(ContainedFileOutcome::Blocked);
        }
        if let Ok(check_file) = std::fs::OpenOptions::new().read(true).open(&path) {
            let Ok(pid) = win_handle::inspect_handle(&check_file) else {
                return Ok(ContainedFileOutcome::Blocked);
            };
            if hid.volume_serial != pid.volume_serial
                || hid.file_index_high != pid.file_index_high
                || hid.file_index_low != pid.file_index_low
            {
                return Ok(ContainedFileOutcome::Blocked);
            }
        } else {
            return Ok(ContainedFileOutcome::Blocked);
        }
    }
    Ok(ContainedFileOutcome::File(file))
}

/// H14-02 + H15-04 + C17-CL-H01 + H17-03 + H18-02 + H18-05: Containment-safe, single-handle
/// file opener shared by bounded reads and streaming SHA-256 hashing. Validates path containment,
/// opened-handle identity (`GetFileInformationByHandle` + `GetFinalPathNameByHandleW` on Windows,
/// `dev/ino` + `O_NOFOLLOW` on Unix), and rejects symlinks/reparse points and hard links.
fn open_contained_file(
    workspace: &Path,
    repo_root: Option<&Path>,
    raw_path: &str,
    verbatim: bool,
) -> Result<Option<std::fs::File>> {
    match open_contained_file_outcome(workspace, repo_root, raw_path, verbatim)? {
        ContainedFileOutcome::File(f) => Ok(Some(f)),
        ContainedFileOutcome::NotFound | ContainedFileOutcome::Blocked => Ok(None),
    }
}

fn read_bytes_contained_bounded(
    workspace: &Path,
    repo_root: Option<&Path>,
    raw_path: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>> {
    read_bytes_contained_bounded_mode(workspace, repo_root, raw_path, max_bytes, false)
}

fn read_bytes_contained_bounded_verbatim(
    workspace: &Path,
    raw_path: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>> {
    read_bytes_contained_bounded_mode(workspace, None, raw_path, max_bytes, true)
}

fn read_bytes_contained_bounded_mode(
    workspace: &Path,
    repo_root: Option<&Path>,
    raw_path: &str,
    max_bytes: usize,
    verbatim: bool,
) -> Result<Option<Vec<u8>>> {
    use std::io::Read;
    let Some(file) = open_contained_file(workspace, repo_root, raw_path, verbatim)? else {
        return Ok(None);
    };
    let mut buf = Vec::with_capacity((max_bytes + 1).min(16_384));
    file.take((max_bytes + 1) as u64).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Ok(None);
    }
    Ok(Some(buf))
}

fn read_file_contained_bounded_outcome(
    workspace: &Path,
    repo_root: Option<&Path>,
    raw_path: &str,
    max_bytes: usize,
) -> Result<ContainedReadOutcome> {
    use std::io::Read;
    let file = match open_contained_file_outcome(workspace, repo_root, raw_path, false)? {
        ContainedFileOutcome::File(f) => f,
        ContainedFileOutcome::NotFound => return Ok(ContainedReadOutcome::NotFound),
        ContainedFileOutcome::Blocked => return Ok(ContainedReadOutcome::Blocked),
    };
    let mut buf = Vec::with_capacity((max_bytes + 1).min(16_384));
    file.take((max_bytes + 1) as u64).read_to_end(&mut buf)?;
    if buf.len() > max_bytes || buf.contains(&0) {
        return Ok(ContainedReadOutcome::Blocked);
    }
    match String::from_utf8(buf) {
        Ok(s) => Ok(ContainedReadOutcome::Text(s)),
        Err(_) => Ok(ContainedReadOutcome::Blocked),
    }
}

/// Text wrapper around `read_bytes_contained_bounded` rejecting NUL/binary and non-UTF8 files.
fn read_file_contained_bounded(
    workspace: &Path,
    repo_root: Option<&Path>,
    raw_path: &str,
    max_bytes: usize,
) -> Result<Option<String>> {
    let Some(buf) = read_bytes_contained_bounded(workspace, repo_root, raw_path, max_bytes)? else {
        return Ok(None);
    };
    if buf.contains(&0) {
        return Ok(None);
    }
    match String::from_utf8(buf) {
        Ok(s) => Ok(Some(s)),
        Err(_) => Ok(None),
    }
}

const MAX_DIGEST_SINGLE_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_DIGEST_AGGREGATE_BYTES: u64 = 64 * 1024 * 1024;

/// M14-02 + H16-06 + C17-CL-H01 + H18-02 + H18-05: Streaming, containment-safe, binary-safe
/// SHA-256 digest of touched/dirty files using a fixed 64 KiB buffer (ZERO multi-GiB Vec
/// accumulation!) and strict per-file (16 MiB) + aggregate (64 MiB) byte budgets.
fn compute_touched_files_digest(workspace: &Path, touched: &HashSet<String>) -> Option<String> {
    compute_touched_files_digest_with_limits(
        workspace,
        touched,
        MAX_DIGEST_SINGLE_FILE_BYTES,
        MAX_DIGEST_AGGREGATE_BYTES,
    )
}

fn compute_touched_files_digest_with_limits(
    workspace: &Path,
    touched: &HashSet<String>,
    max_file_bytes: u64,
    max_total_bytes: u64,
) -> Option<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    if touched.is_empty() {
        return None;
    }
    let mut sorted: Vec<&String> = touched.iter().collect();
    sorted.sort();
    let mut outer = Sha256::new();
    let mut total_bytes: u64 = 0;
    let mut chunk = [0u8; 64 * 1024];

    for rel in sorted {
        let resolved = resolve_safe_path_verbatim(workspace, rel, true).ok()?;
        let exists = match std::fs::symlink_metadata(&resolved) {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => return None,
        };
        outer.update(&(rel.len() as u64).to_le_bytes());
        outer.update(rel.as_bytes());
        if !exists {
            outer.update([0x01]); // deleted tracked file marker
        } else {
            let mut file = open_contained_file(workspace, None, rel, true).ok()??;
            let mut file_hasher = Sha256::new();
            let mut file_len: u64 = 0;
            loop {
                let n = file.read(&mut chunk).ok()?;
                if n == 0 {
                    break;
                }
                let n64 = n as u64;
                file_len = file_len.saturating_add(n64);
                total_bytes = total_bytes.saturating_add(n64);
                if file_len > max_file_bytes || total_bytes > max_total_bytes {
                    return None;
                }
                file_hasher.update(&chunk[..n]);
            }
            let file_digest = file_hasher.finalize();
            outer.update([0x02]); // present file marker
            outer.update(&file_len.to_le_bytes());
            outer.update(file_digest.as_slice());
        }
    }
    Some(
        outer
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    )
}

fn is_symlink_or_reparse(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

/// H12-04 / H13-03: Containment-preserving write that creates missing directories component-by-component,
/// rejects symlinks/reparse points and Windows reserved names, opens WITHOUT truncating first (`truncate(false)`),
/// validates BOTH the opened file handle's metadata (`file.metadata()`) AND canonical path containment BEFORE
/// calling `file.set_len(0)` and writing! Uses `O_NOFOLLOW` on Unix.
fn write_file_contained(workspace: &Path, target: &Path, content: &str) -> Result<()> {
    let canon_root = std::fs::canonicalize(workspace)?;
    let rel = target
        .strip_prefix(&canon_root)
        .map_err(|_| anyhow!("Target path is outside canonical workspace root"))?;
    let mut cur = canon_root.clone();
    let comps: Vec<_> = rel.components().collect();
    if comps.is_empty() {
        return Err(anyhow!("Refusing to overwrite workspace root directory"));
    }
    for comp in &comps[..comps.len() - 1] {
        let std::path::Component::Normal(seg) = comp else {
            return Err(anyhow!("Invalid directory component in target path"));
        };
        if is_windows_reserved_name(seg) {
            return Err(anyhow!("Reserved device name `{}` forbidden", seg.to_string_lossy()));
        }
        cur.push(seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_symlink_or_reparse(&meta) || !meta.is_dir() {
                    return Err(anyhow!("Blocked symlink or non-directory ancestor `{}`", cur.display()));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&cur)?;
            }
            Err(e) => return Err(anyhow!("Failed checking ancestor `{}`: {e}", cur.display())),
        }
        let canon_dir = std::fs::canonicalize(&cur)?;
        if !canon_dir.starts_with(&canon_root) {
            return Err(anyhow!("Directory `{}` escaped workspace sandbox", cur.display()));
        }
    }
    let std::path::Component::Normal(file_seg) = comps[comps.len() - 1] else {
        return Err(anyhow!("Invalid filename component"));
    };
    if is_windows_reserved_name(file_seg) {
        return Err(anyhow!("Reserved device filename `{}` forbidden", file_seg.to_string_lossy()));
    }
    cur.push(file_seg);
    if let Ok(meta) = std::fs::symlink_metadata(&cur) {
        if is_symlink_or_reparse(&meta) {
            return Err(anyhow!("Refusing to write through symlink/reparse point `{}`", cur.display()));
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    // H13-03: NEVER truncate during open() — validate opened handle & containment FIRST, then set_len(0)!
    opts.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts.open(&cur)?;
    let handle_meta = file.metadata()?;
    if !handle_meta.is_file() || is_symlink_or_reparse(&handle_meta) {
        return Err(anyhow!("Opened handle for `{}` is not a regular file", cur.display()));
    }
    let post_meta = std::fs::symlink_metadata(&cur)?;
    if is_symlink_or_reparse(&post_meta) {
        return Err(anyhow!("Detected symlink race on `{}`", cur.display()));
    }
    // H14-01: Bind opened handle identity to validated path AND reject hard-linked targets!
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if handle_meta.dev() != post_meta.dev() || handle_meta.ino() != post_meta.ino() {
            return Err(anyhow!("Opened handle inode mismatch (path race) on `{}`", cur.display()));
        }
        if handle_meta.nlink() > 1 {
            return Err(anyhow!("Refusing to overwrite hard-linked file `{}` (nlink={})", cur.display(), handle_meta.nlink()));
        }
    }
    #[cfg(windows)]
    {
        // C15-02: Validate NTFS volume serial, file index, link count (<= 1), and final handle path
        // directly on the opened handle BEFORE calling `set_len(0)` so NTFS hard links & swaps cannot escape!
        let hid = win_handle::inspect_handle(&file)?;
        if hid.number_of_links > 1 {
            return Err(anyhow!(
                "Refusing to overwrite NTFS hard-linked file `{}` (nlink={})",
                cur.display(),
                hid.number_of_links
            ));
        }
        if !win_handle::handle_in_root(&hid.final_path, &canon_root) {
            return Err(anyhow!(
                "Opened handle `{}` resolved outside canonical workspace root",
                hid.final_path.display()
            ));
        }
        let check_file = std::fs::OpenOptions::new().read(true).open(&cur)?;
        let pid = win_handle::inspect_handle(&check_file)?;
        if hid.volume_serial != pid.volume_serial
            || hid.file_index_high != pid.file_index_high
            || hid.file_index_low != pid.file_index_low
        {
            return Err(anyhow!(
                "Opened handle file-ID mismatch (path race) on `{}`",
                cur.display()
            ));
        }
    }
    let canon_file = std::fs::canonicalize(&cur)?;
    if !canon_file.starts_with(&canon_root) {
        return Err(anyhow!("Opened file `{}` escaped workspace sandbox", cur.display()));
    }
    use std::io::{Seek, SeekFrom, Write};
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(content.as_bytes())?;
    file.sync_data()?;
    Ok(())
}

/// H13-02: Read-only snapshot identity verifier shared by `review::extract_diff` and `worker::audit_work_order_diff`.
/// Validates that `wt_path` is a registered git worktree for `wo` AND that its current read-only diff matches
/// the recorded `verified_patch_sha256` (or exact stored non-truncated diff when uncertified).
pub fn worktree_matches_work_order_snapshot(wo: &WorkOrder, wt_path: &Path) -> bool {
    let Ok(canon_wt) = validate_registered_git_worktree(
        Path::new(&wo.repo_path),
        wt_path,
        wo.branch_name.as_deref(),
    ) else {
        return false;
    };
    let Ok(bytes) = capture_worktree_diff_bytes_readonly(&canon_wt) else {
        return false;
    };
    if let Some(expected_sha) = wo.verified_patch_sha256.as_deref().filter(|s| !s.is_empty()) {
        return sha256_bytes(&bytes) == expected_sha;
    }
    if let Some(stored) = wo.git_diff.as_deref() {
        if stored.ends_with("\n…[truncated]") {
            return false;
        }
        return String::from_utf8_lossy(&bytes) == stored;
    }
    false
}

/// M12-08 / H13-04: Read full untruncated diff for a Work Order using STRICTLY READ-ONLY diff capture
/// (isolated temporary `GIT_INDEX_FILE` — NEVER mutates the worktree's real `.git/index`!).
pub fn read_full_work_order_diff(db: &Db, wo_id: &str) -> Result<Value> {
    let wo = db
        .get_work_order(wo_id)?
        .ok_or_else(|| anyhow!("Work order {wo_id} not found"))?;
    let stored = wo.git_diff.clone().unwrap_or_default();
    let stored_truncated = stored.ends_with("\n…[truncated]");
    if wo.use_worktree {
        if let Some(wt) = wo.worktree_path.as_deref() {
            if let Ok(canon_wt) = validate_registered_git_worktree(
                Path::new(&wo.repo_path),
                Path::new(wt),
                wo.branch_name.as_deref(),
            ) {
                if let Ok(bytes) = capture_worktree_diff_bytes_readonly(&canon_wt) {
                    let live_sha = sha256_bytes(&bytes);
                    let hash_matches = wo
                        .verified_patch_sha256
                        .as_deref()
                        .map(|expected| expected == live_sha);
                    let full_text = String::from_utf8_lossy(&bytes).into_owned();
                    return Ok(json!({
                        "work_order_id": wo.id,
                        "source": "worktree",
                        "full_diff": full_text,
                        "total_bytes": bytes.len(),
                        "truncated_preview": stored_truncated,
                        "complete": true,
                        "live_sha256": live_sha,
                        "hash_matches": hash_matches,
                    }));
                }
            }
        }
    }
    Ok(json!({
        "work_order_id": wo.id,
        "source": if wo.use_worktree { "stored_worktree" } else { "stored_inplace" },
        "full_diff": stored,
        "total_bytes": stored.len(),
        "truncated_preview": stored_truncated,
        "complete": !stored_truncated,
        "live_sha256": null,
        "hash_matches": null,
    }))
}

fn strip_allowed_abs_prefix(
    raw: &str,
    workspace: &Path,
    canon_ws: &Path,
    repo_root: Option<&Path>,
) -> String {
    let norm = |s: &str| {
        s.replace('\\', "/")
            .trim_start_matches("//?/")
            .trim_end_matches('/')
            .to_string()
    };
    let candidate = norm(raw);
    let cand_cmp = if cfg!(windows) {
        candidate.to_ascii_lowercase()
    } else {
        candidate.clone()
    };

    let mut bases: Vec<String> = vec![
        norm(&workspace.to_string_lossy()),
        norm(&canon_ws.to_string_lossy()),
    ];
    if let Some(rr) = repo_root {
        bases.push(norm(&rr.to_string_lossy()));
        if let Ok(crr) = std::fs::canonicalize(rr) {
            bases.push(norm(&crr.to_string_lossy()));
        }
    }

    for base in bases {
        if base.is_empty() {
            continue;
        }
        let base_cmp = if cfg!(windows) {
            base.to_ascii_lowercase()
        } else {
            base.clone()
        };
        if cand_cmp == base_cmp {
            return ".".to_string();
        }
        let prefix_cmp = format!("{base_cmp}/");
        if cand_cmp.starts_with(&prefix_cmp) {
            return candidate[base.len() + 1..].to_string();
        }
    }
    raw.to_string()
}

fn is_ignored_entry(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | "node_modules"
            | "target"
            | ".equinox-worktrees"
            | "dist"
            | ".next"
            | ".nuxt"
            | ".output"
            | ".vercel"
            | "__pycache__"
            | "vendor"
            | ".claude"
            | ".codex"
            | ".local"
            | "storage"
            | "test-results"
    )
}

/// H19-01: Explicit Git discovery result separating a confirmed non-Git directory from an
/// operational Git failure (corrupt `.git`, dubious ownership, IO error, missing Git binary).
#[derive(Debug, Clone, PartialEq, Eq)]
enum GitRepoState {
    GitRoot(PathBuf),
    NotAGitRepo,
}

fn has_git_marker_in_ancestors(dir: &Path) -> Result<bool> {
    if std::env::var_os("GIT_DIR").is_some() {
        return Ok(true);
    }
    let canon = std::fs::canonicalize(dir)
        .with_context(|| format!("Failed canonicalizing directory {}", dir.display()))?;
    for anc in canon.ancestors() {
        if anc
            .join(".git")
            .try_exists()
            .with_context(|| format!("Failed checking .git marker in {}", anc.display()))?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn detect_git_toplevel(dir: &Path) -> Result<GitRepoState> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .with_context(|| format!("Failed executing `git rev-parse --show-toplevel` in {}", dir.display()))?;
    if out.status.success() {
        let raw = String::from_utf8(out.stdout)
            .context("Non-UTF-8 repository root returned by `git rev-parse --show-toplevel`")?;
        let trimmed = raw.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            anyhow::bail!("`git rev-parse --show-toplevel` returned an empty path");
        }
        return Ok(GitRepoState::GitRoot(PathBuf::from(trimmed)));
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let low = stderr.to_ascii_lowercase();
    if out.status.code() == Some(128)
        && low.contains("not a git repository")
        && !has_git_marker_in_ancestors(dir)?
    {
        return Ok(GitRepoState::NotAGitRepo);
    }
    anyhow::bail!(
        "Git repository discovery failed in `{}` (exit {:?}): {}",
        dir.display(),
        out.status.code(),
        stderr.trim()
    )
}

fn create_git_worktree(repo: &Path, wo_id: &str) -> Result<(PathBuf, String)> {
    // Store temporary worktrees under ~/.equinox/worktrees/<wo_id> so we never leave
    // untracked `.equinox-worktrees/` folders inside user repositories.
    let wt_root = crate::config::EquinoxConfig::home_dir().join("worktrees");
    create_git_worktree_in_root(repo, &wt_root, wo_id)
}

fn create_git_worktree_in_root(
    repo: &Path,
    wt_root: &Path,
    wo_id: &str,
) -> Result<(PathBuf, String)> {
    std::fs::create_dir_all(wt_root)?;
    let wt_path = wt_root.join(wo_id);
    let branch = format!("equinox/{wo_id}");
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .arg("worktree")
        .arg("add")
        .arg(&wt_path)
        .arg("-b")
        .arg(&branch)
        .arg("HEAD")
        .output()
        .context("Failed to execute git worktree add")?;
    if !out.status.success() {
        return Err(anyhow!(
            "{}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    // Hydrate gitignored dependency/asset folders cleanly so JS/TS (`tsc`/`vitest`) & RustEmbed verify immediately
    hydrate_worktree_deps(repo, &wt_path);
    Ok((wt_path, branch))
}

/// Safely syncs up to 6 dirty/untracked `files_hint` text files (<= 2 MiB each) from the main
/// working tree into the isolated worktree and commits them as the ephemeral baseline on
/// `equinox/<wo_id>` so:
/// 1. Local workers can read/edit uncommitted files delegated by frontier agents;
/// 2. `git diff HEAD` inside the worktree captures ONLY the worker's incremental edits;
/// 3. `apply_worktree_to_repo` cleanly patches the main repo without leaking baseline bytes.
fn overlay_dirty_hint_files_into_worktree(
    repo_root: &Path,
    repo_dir: &Path,
    wt_root: &Path,
    effective_ws: &Path,
    files_hint: &[String],
) -> Result<Vec<String>> {
    const MAX_OVERLAY_FILES: usize = 6;
    const MAX_OVERLAY_BYTES: usize = 2 * 1024 * 1024;
    let canon_wt_root = std::fs::canonicalize(wt_root)?;
    let mut overlaid_git_rels = Vec::new();
    let mut seen = HashSet::new();

    for raw_hint in files_hint.iter().take(MAX_OVERLAY_FILES) {
        let hint = raw_hint.trim();
        if hint.is_empty() {
            continue;
        }
        // Only copy regular, non-symlink, non-hardlinked UTF-8 files strictly inside source repo.
        let src_text = match read_file_contained_bounded_outcome(
            repo_dir,
            Some(repo_root),
            hint,
            MAX_OVERLAY_BYTES,
        ) {
            Ok(ContainedReadOutcome::Text(t)) => t,
            _ => continue,
        };
        let dst_path = match resolve_safe_path_with_repo(effective_ws, Some(repo_root), hint, false) {
            Ok(p) => p,
            Err(_) => continue,
        };
        // Skip if worktree already has identical bytes at this path.
        if let Ok(Some(existing)) =
            read_file_contained_bounded(effective_ws, Some(repo_root), hint, MAX_OVERLAY_BYTES)
        {
            if existing == src_text {
                continue;
            }
        }
        // Compute path relative to worktree root for `git add`.
        let Ok(rel_from_wt) = dst_path.strip_prefix(&canon_wt_root) else {
            continue;
        };
        let git_rel = rel_from_wt.to_string_lossy().replace('\\', "/");
        if git_rel.is_empty() || !seen.insert(git_rel.clone()) {
            continue;
        }
        if write_file_contained(effective_ws, &dst_path, &src_text).is_err() {
            continue;
        }
        overlaid_git_rels.push(git_rel);
    }

    if !overlaid_git_rels.is_empty() {
        let mut add_cmd = Command::new("git");
        add_cmd.arg("-C").arg(wt_root).args(["add", "--"]);
        for rel in &overlaid_git_rels {
            add_cmd.arg(rel);
        }
        let add_out = add_cmd
            .output()
            .context("Failed staging baseline overlay in worktree")?;
        if !add_out.status.success() {
            return Err(anyhow!(
                "git add baseline overlay failed: {}",
                String::from_utf8_lossy(&add_out.stderr).trim()
            ));
        }
        let commit_out = Command::new("git")
            .arg("-C")
            .arg(wt_root)
            .args([
                "-c",
                "user.name=Equinox",
                "-c",
                "user.email=equinox@local",
                "commit",
                "--no-verify",
                "--no-gpg-sign",
                "-m",
                "equinox: sync working-tree baseline",
            ])
            .output()
            .context("Failed committing baseline overlay in worktree")?;
        if !commit_out.status.success() {
            let stdout = String::from_utf8_lossy(&commit_out.stdout);
            let stderr = String::from_utf8_lossy(&commit_out.stderr);
            let combined_lower = format!("{stdout}\n{stderr}").to_ascii_lowercase();
            // R7-WT (wo_463cda05f2): Git prints "nothing to commit" to STDOUT, not stderr!
            if !combined_lower.contains("nothing to commit")
                && !combined_lower.contains("nothing added to commit")
            {
                return Err(anyhow!(
                    "git commit baseline overlay failed: {} {}",
                    stderr.trim(),
                    stdout.trim()
                ));
            }
            overlaid_git_rels.clear();
        }
    }

    Ok(overlaid_git_rels)
}

const WORKTREE_JUNCTION_DIRS: &[&str] = &[
    "node_modules",
    "web/node_modules",
    "frontend/node_modules",
    "app/node_modules",
    ".nuxt",
    "web/.nuxt",
];

fn hydrate_worktree_deps(repo: &Path, wt: &Path) {
    // 1. Zero-copy read-through junction/symlink for gitignored node_modules & Nuxt build cache
    for rel in WORKTREE_JUNCTION_DIRS {
        let src = repo.join(rel);
        let dst = wt.join(rel);
        if src.is_dir() && !dst.exists() {
            if let Some(parent) = dst.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            link_dir_junction(&src, &dst);
        }
    }
    // 2. If RustEmbed expects `web/dist` (gitignored), ensure minimal placeholder exists in worktree
    if repo.join("Cargo.toml").is_file() && repo.join("web/dist").is_dir() && !wt.join("web/dist").exists() {
        let _ = std::fs::create_dir_all(wt.join("web/dist"));
        let _ = std::fs::write(wt.join("web/dist/index.html"), "<!doctype html><html><body>worktree</body></html>");
    }
    // 3. Copy lightweight Godot 4 metadata caches (NEVER junction `.godot/` so headless Godot
    //    inside Safe copy worktrees never locks or mutates the main checkout's `.godot/` cache).
    hydrate_godot_worktree_metadata(repo, wt);
}

pub(crate) fn hydrate_godot_worktree_metadata(repo: &Path, wt: &Path) {
    if !repo.join("project.godot").is_file() || !repo.join(".godot").is_dir() {
        return;
    }
    let dst_dir = wt.join(".godot");
    if std::fs::create_dir_all(&dst_dir).is_err() {
        return;
    }
    for rel in [
        "global_script_class_cache.cfg",
        "uid_cache.bin",
        "extension_list.cfg",
    ] {
        let src = repo.join(".godot").join(rel);
        let dst = dst_dir.join(rel);
        if dst.exists() {
            continue;
        }
        if let Ok(meta) = std::fs::metadata(&src) {
            if meta.is_file() && meta.len() <= 8 * 1024 * 1024 {
                let _ = std::fs::copy(&src, &dst);
            }
        }
    }
    // Never junction writable `.godot/imported` into a Safe copy worktree so verification commands
    // cannot mutate or delete imported assets in the main checkout (R10 security invariant).
}

fn link_dir_junction(src: &Path, dst: &Path) {
    #[cfg(windows)]
    {
        let _ = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(dst)
            .arg(src)
            .output();
    }
    #[cfg(unix)]
    {
        let _ = std::os::unix::fs::symlink(src, dst);
    }
}

fn unlink_worktree_junctions(wt: &Path) {
    for rel in WORKTREE_JUNCTION_DIRS {
        let dst = wt.join(rel);
        if dst.symlink_metadata().is_ok() {
            #[cfg(windows)]
            {
                let _ = Command::new("cmd").args(["/C", "rmdir"]).arg(&dst).output();
            }
            #[cfg(unix)]
            {
                let _ = std::fs::remove_file(&dst);
            }
        }
    }
}

fn cleanup_git_worktree(repo: &Path, wt: &Path, branch: Option<&str>) {
    unlink_worktree_junctions(wt);
    let _ = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["worktree", "remove", "--force"])
        .arg(wt)
        .output();
    if let Some(b) = branch {
        let _ = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["branch", "-D", b])
            .output();
    }
}

fn strip_tool_call_xml(text: &str) -> String {
    if let Some(s) = text.find("<parameter=summary>") {
        let after = &text[s + "<parameter=summary>".len()..];
        if let Some(e) = after.find("</parameter>") {
            return after[..e].trim().to_string();
        }
    }
    text.replace("<tool_call>", "")
        .replace("</tool_call>", "")
        .trim()
        .to_string()
}

fn sha256_bytes(input: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(input);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// H13-04: Strictly READ-ONLY worktree diff capture using an isolated temporary `GIT_INDEX_FILE` copy,
/// so `GET /api/work-orders/{id}/diff` and audit verification NEVER mutate the worktree's real `.git/index`!
fn capture_worktree_diff_bytes_readonly(dir: &Path) -> Result<Vec<u8>> {
    let head_out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .context("Failed resolving HEAD in isolated worktree")?;
    if !head_out.status.success() {
        let stderr = String::from_utf8_lossy(&head_out.stderr);
        return Err(anyhow!("HEAD inválido na worktree isolada: {stderr}"));
    }
    let idx_path_out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--git-path", "index"])
        .output()
        .context("Failed resolving git index path")?;
    if !idx_path_out.status.success() {
        return Err(anyhow!("Não foi possível localizar o índice Git da worktree"));
    }
    let rel_idx = String::from_utf8_lossy(&idx_path_out.stdout).trim().to_string();
    let real_idx = if Path::new(&rel_idx).is_absolute() {
        PathBuf::from(&rel_idx)
    } else {
        dir.join(&rel_idx)
    };
    let tmp_idx = std::env::temp_dir().join(format!(
        "eqx_ro_idx_{}_{}",
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    if real_idx.is_file() {
        std::fs::copy(&real_idx, &tmp_idx)
            .context("Failed copying worktree index to temporary read-only index")?;
    }
    struct TempFileGuard(PathBuf);
    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _cleanup = TempFileGuard(tmp_idx.clone());

    let add_out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .env("GIT_INDEX_FILE", &tmp_idx)
        .args(["add", "-N", "."])
        .output()
        .context("Failed executing read-only git add -N . on temp index")?;
    if !add_out.status.success() {
        let stderr = String::from_utf8_lossy(&add_out.stderr);
        return Err(anyhow!("Read-only git add -N . failed: {stderr}"));
    }
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .env("GIT_INDEX_FILE", &tmp_idx)
        .args([
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--binary",
            "--submodule=short",
            "--ignore-submodules=none",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "HEAD",
        ])
        .output()
        .context("Failed executing read-only git diff in worktree")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow!("Read-only git diff failed in worktree: {stderr}"));
    }
    Ok(out.stdout)
}

/// Captures exact, untruncated raw patch bytes of a worktree against HEAD (includes staged + unstaged + untracked),
/// strictly validating every git exit code and suppressing external diff/textconv/noprefix configs.
fn capture_full_worktree_diff_bytes(dir: &Path) -> Result<Vec<u8>> {
    // Include untracked files in diff via temporary intent-to-add (`git add -N .`) inside isolated worktree
    let add_out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["add", "-N", "."])
        .output()
        .context("Failed executing git add -N . in worktree")?;
    if !add_out.status.success() {
        let stderr = String::from_utf8_lossy(&add_out.stderr);
        return Err(anyhow!("git add -N . failed in worktree: {stderr}"));
    }
    let head_out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .context("Failed resolving HEAD in isolated worktree")?;
    if !head_out.status.success() {
        let stderr = String::from_utf8_lossy(&head_out.stderr);
        return Err(anyhow!(
            "HEAD inválido na worktree isolada — abortado para não omitir alterações staged: {stderr}"
        ));
    }
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--binary",
            "--submodule=short",
            "--ignore-submodules=none",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "HEAD",
        ])
        .output()
        .context("Failed executing git diff in worktree")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow!("git diff failed in worktree: {stderr}"));
    }
    Ok(out.stdout)
}

fn capture_git_diff(dir: &Path) -> Result<String> {
    let bytes = capture_full_worktree_diff_bytes(dir)?;
    let diff = String::from_utf8_lossy(&bytes);
    Ok(truncate(&diff, 32_000))
}

/// M20-03: Fallible HEAD presence check distinguishing a genuinely unborn initial branch
/// (`symbolic-ref --quiet HEAD` succeeds while `rev-parse --verify HEAD` reports no commits yet)
/// from operational Git failures (corrupt repo, missing git binary, permission error).
fn has_git_head(dir: &Path) -> Result<bool> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .with_context(|| format!("Failed executing `git rev-parse --verify HEAD` in {}", dir.display()))?;
    if out.status.success() {
        return Ok(true);
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let low = stderr.to_ascii_lowercase();
    if out.status.code() == Some(128)
        && (low.contains("needed a single revision") || low.contains("unknown revision"))
    {
        let sym = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["symbolic-ref", "--quiet", "HEAD"])
            .output()
            .with_context(|| format!("Failed checking unborn HEAD in {}", dir.display()))?;
        if sym.status.success() {
            return Ok(false);
        }
    }
    anyhow::bail!(
        "Failed determining Git HEAD state in `{}` (exit {:?}): {}",
        dir.display(),
        out.status.code(),
        stderr.trim()
    )
}

/// M21-03: Computes Git's canonical empty tree object ID for the repository's hash format
/// (SHA-1 `4b825dc...` or SHA-256 `6ef19b4...`) without relying on `/dev/null` portability.
fn git_empty_tree_oid(dir: &Path) -> Result<String> {
    use std::io::Write;
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["hash-object", "-t", "tree", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .with_context(|| format!("Failed spawning `git hash-object -t tree --stdin` in {}", dir.display()))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&[]);
    }
    let out = child
        .wait_with_output()
        .context("Failed waiting for `git hash-object -t tree --stdin`")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("`git hash-object -t tree --stdin` failed: {}", stderr.trim());
    }
    let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if oid.is_empty() {
        anyhow::bail!("`git hash-object -t tree --stdin` returned empty OID");
    }
    Ok(oid)
}

fn capture_scoped_in_place_diff(dir: &Path, touched: &HashSet<String>) -> Result<String> {
    if touched.is_empty() {
        return Ok(String::new());
    }
    let mut sorted: Vec<&String> = touched.iter().collect();
    sorted.sort();
    let has_head = has_git_head(dir)?;
    // M19-01 + M21-03: Pass `--literal-pathspecs` BEFORE `-C` so filenames containing Git glob syntax
    // (such as `src/[a]pi.rs`) are ALWAYS literal filenames; when HEAD is genuinely unborn, diff
    // against Git's empty tree so staged-only AND staged+unstaged tracked additions are captured!
    let base_tree = if has_head {
        "HEAD".to_string()
    } else {
        git_empty_tree_oid(dir)?
    };
    let mut cmd = Command::new("git");
    cmd.arg("--literal-pathspecs")
        .arg("-C")
        .arg(dir)
        .args([
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ])
        .arg(&base_tree);
    cmd.arg("--");
    for p in &sorted {
        cmd.arg(p);
    }
    let out = cmd.output().context("Failed executing scoped git diff")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow!("scoped git diff failed: {stderr}"));
    }
    let mut diff = String::from_utf8_lossy(&out.stdout).to_string();

    // Also include newly created untracked files in the scoped diff without touching git index
    for p in &sorted {
        let ls_out = Command::new("git")
            .arg("--literal-pathspecs")
            .arg("-C")
            .arg(dir)
            .args(["ls-files", "--error-unmatch", "--", p])
            .output()
            .with_context(|| format!("Failed checking git tracking state for `{p}`"))?;
        let tracked = if ls_out.status.success() {
            true
        } else if ls_out.status.code() == Some(1) {
            false
        } else {
            let stderr = String::from_utf8_lossy(&ls_out.stderr);
            return Err(anyhow!(
                "`git --literal-pathspecs ls-files` failed for `{p}` (exit {:?}): {}",
                ls_out.status.code(),
                stderr.trim()
            ));
        };
        if !tracked {
            // H17-03 + H18-02: Read untracked files ONLY through the verbatim opened-handle contained reader
            let resolved = resolve_safe_path_verbatim(dir, p, true)?;
            let exists = match std::fs::symlink_metadata(&resolved) {
                Ok(m) if is_symlink_or_reparse(&m) => {
                    return Err(anyhow!(
                        "Contenção rejeitada: arquivo não rastreado `{p}` é symlink/reparse point."
                    ));
                }
                Ok(m) => m.is_file(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => {
                    return Err(anyhow!(
                        "Falha ao inspecionar arquivo não rastreado `{p}` para captura de diff: {e}"
                    ));
                }
            };
            if exists {
                if !diff.is_empty() && !diff.ends_with('\n') {
                    diff.push('\n');
                }
                let bytes = read_bytes_contained_bounded_verbatim(dir, p, 4 * 1024 * 1024)?
                    .ok_or_else(|| {
                        anyhow!(
                            "Contenção rejeitada ao ler arquivo não rastreado `{p}` (symlink/hardlink/tamanho excedido)."
                        )
                    })?;
                if !bytes.contains(&0) {
                    if let Ok(content) = String::from_utf8(bytes) {
                        let lines: Vec<&str> = content.lines().collect();
                        diff.push_str(&format!(
                            "diff --git a/{p} b/{p}\nnew file mode 100644\n--- /dev/null\n+++ b/{p}\n@@ -0,0 +1,{} @@\n",
                            lines.len()
                        ));
                        for line in lines {
                            diff.push('+');
                            diff.push_str(line);
                            diff.push('\n');
                        }
                        continue;
                    }
                }
                diff.push_str(&format!(
                    "diff --git a/{p} b/{p}\nnew file mode 100644\nBinary files /dev/null and b/{p} differ\n"
                ));
            }
        }
    }

    Ok(truncate(&diff, 32_000))
}

fn emit(tx: &broadcast::Sender<String>, event_type: &str, payload: Value) {
    let msg = json!({"type": event_type, "data": payload}).to_string();
    let _ = tx.send(msg);
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push_str("\n…[truncated]");
        out
    }
}

#[allow(dead_code)]
fn _keep_duration_import(_: Duration) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_sandbox_blocks_path_traversal_and_patches_files() {
        let dir = std::env::temp_dir().join(format!("equinox_wo_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("hello.txt"), "alpha\nbeta\ngamma\n").unwrap();

        let (ok, _) = execute_worker_tool(&dir, &dir, "read_file", &json!({"path": "../secret.txt"}), None);
        assert!(!ok);

        // Verify CRLF Windows files patch cleanly when LLM emits LF old_text
        std::fs::write(dir.join("crlf.txt"), "line1\r\nline2\r\nline3\r\n").unwrap();
        let (ok, _) = execute_worker_tool(
            &dir,
            &dir,
            "patch_file",
            &json!({"path": "crlf.txt", "old_text": "line1\nline2", "new_text": "line1\nLINE2_FIXED"}),
            None,
        );
        assert!(ok);
        let crlf_after = std::fs::read_to_string(dir.join("crlf.txt")).unwrap();
        assert!(crlf_after.contains("LINE2_FIXED\r\n"));

        let (ok, _) = execute_worker_tool(
            &dir,
            &dir,
            "patch_file",
            &json!({"path": "hello.txt", "old_text": "beta", "new_text": "BETA_PATCHED"}),
            None,
        );
        assert!(ok);
        let content = std::fs::read_to_string(dir.join("hello.txt")).unwrap();
        assert!(content.contains("BETA_PATCHED"));

        // Verify list_files returns relative paths properly on Windows and skips .claude/vendor/.nuxt
        std::fs::create_dir_all(dir.join(".claude/worktrees/old")).unwrap();
        std::fs::write(dir.join(".claude/worktrees/old/stale.txt"), "stale").unwrap();
        std::fs::create_dir_all(dir.join("vendor")).unwrap();
        std::fs::write(dir.join("vendor/lib.php"), "php").unwrap();

        let (ok, listed) = execute_worker_tool(&dir, &dir, "list_files", &json!({"path": "."}), None);
        assert!(ok);
        assert!(listed.contains("hello.txt"));
        assert!(!listed.contains("stale.txt"));
        assert!(!listed.contains("lib.php"));

        // Verify `&&` chained verification commands work on Windows (PowerShell 5.1 rejects `&&`)
        let (ok_chain, out_chain) = run_shell_in_dir(&dir, "echo first && echo second");
        assert!(ok_chain, "chained verify failed: {out_chain}");
        assert!(out_chain.contains("first") && out_chain.contains("second"));

        // Verify absolute path inside workspace resolves cleanly, while outside absolute path stays blocked
        let abs_inside = dir.join("hello.txt").to_string_lossy().to_string();
        let (ok_abs, out_abs) = execute_worker_tool(&dir, &dir, "read_file", &json!({"path": abs_inside}), None);
        assert!(ok_abs, "expected in-workspace absolute path to resolve: {out_abs}");
        assert!(out_abs.contains("BETA_PATCHED"));
        let outside = std::env::temp_dir().join("outside_sandbox_should_fail.txt").to_string_lossy().to_string();
        let (ok_out, _) = execute_worker_tool(&dir, &dir, "read_file", &json!({"path": outside}), None);
        assert!(!ok_out, "outside absolute path must remain blocked");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn smart_worktree_auto_mode_isolates_main_repo_and_runs_in_place_on_linked_worktree() {
        let base = std::env::temp_dir().join(format!("equinox_wt_auto_{}", Uuid::new_v4()));
        let main_repo = base.join("main_repo");
        let linked_wt = base.join("linked_wt");
        std::fs::create_dir_all(&main_repo).unwrap();

        let run_git = |dir: &Path, args: &[&str]| {
            let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_git(&main_repo, &["init"]);
        run_git(&main_repo, &["config", "user.email", "test@equinox.local"]);
        run_git(&main_repo, &["config", "user.name", "Equinox Test"]);
        std::fs::write(main_repo.join("README.md"), "hello\n").unwrap();
        run_git(&main_repo, &["add", "."]);
        run_git(&main_repo, &["commit", "-m", "init"]);

        // Main checkout has .git directory -> should isolate
        assert!(should_isolate_worktree(&main_repo));

        // Linked worktree has .git file -> should auto-run in-place with scoped diff
        run_git(
            &main_repo,
            &["worktree", "add", linked_wt.to_str().unwrap(), "-b", "feat/test"],
        );
        assert!(!should_isolate_worktree(&linked_wt));

        let _ = Command::new("git")
            .arg("-C")
            .arg(&main_repo)
            .args(["worktree", "remove", "--force", linked_wt.to_str().unwrap()])
            .output();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn scope_gate_and_completeness_gate_prevent_false_positives_and_oversized_specs() {
        let dir = std::env::temp_dir().join(format!("equinox_gates_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let big_file = dir.join("BigWidget.vue");
        let big_body: String = (0..700).map(|i| format!("// line {i}\n")).collect();
        std::fs::write(&big_file, big_body).unwrap();

        // Oversized >3 files -> rejected immediately
        let too_many = vec!["a.js".into(), "b.js".into(), "c.js".into(), "d.js".into()];
        assert!(assess_local_scope(dir.to_str().unwrap(), "short spec", &too_many).is_some());

        // Large file (>600 lines) with complex spec (>1100 chars) -> rejected immediately
        let long_spec = "Step 1... ".repeat(150);
        assert!(
            assess_local_scope(dir.to_str().unwrap(), &long_spec, &["BigWidget.vue".into()])
                .is_some()
        );

        // Focused 1-file micro-slice -> allowed
        assert!(
            assess_local_scope(dir.to_str().unwrap(), "Add unit test for sum()", &["calc.test.js".into()])
                .is_none()
        );

        // Completeness Gate: catches missing new test file & partial 1-of-4 completion!
        let mut touched = HashSet::new();
        touched.insert("BigWidget.vue".to_string());
        let hints = vec![
            "BigWidget.vue".to_string(),
            "locales/pt-BR.json".to_string(),
            "__tests__/BigWidget.compacto.test.js".to_string(),
        ];
        let (missing_all, missing_tests) = missing_required_files(&dir, &hints, &touched, "");
        assert_eq!(missing_all.len(), 2);
        assert_eq!(missing_tests, vec!["__tests__/BigWidget.compacto.test.js".to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_lines_and_resilient_patch_recover_whitespace_and_line_prefixes() {
        let dir = std::env::temp_dir().join(format!("equinox_edit_resilient_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let sample = "func foo():\n\tvar x = 1\n\tvar y = 2\n\treturn x + y\n";
        std::fs::write(dir.join("game.gd"), sample).unwrap();

        // 1. patch_file recovers when local LLM uses spaces instead of tabs (Tier 3 trimmed-line unique match)
        let (ok, msg) = execute_worker_tool(
            &dir,
            &dir,
            "patch_file",
            &json!({
                "path": "game.gd",
                "old_text": "    var x = 1\n    var y = 2",
                "new_text": "\tvar x = 10\n\tvar y = 20"
            }),
            None,
        );
        assert!(ok, "whitespace-tolerant patch should succeed: {msg}");
        let after1 = std::fs::read_to_string(dir.join("game.gd")).unwrap();
        assert!(after1.contains("\tvar x = 10\n\tvar y = 20"));

        // 2. patch_file strips accidental `read_file` line-number prefixes (Tier 2)
        let (ok2, msg2) = execute_worker_tool(
            &dir,
            &dir,
            "patch_file",
            &json!({
                "path": "game.gd",
                "old_text": "2: \tvar x = 10\n3: \tvar y = 20",
                "new_text": "2: \tvar x = 100\n3: \tvar y = 200"
            }),
            None,
        );
        assert!(ok2, "line-prefix stripped patch should succeed: {msg2}");
        let after2 = std::fs::read_to_string(dir.join("game.gd")).unwrap();
        assert!(after2.contains("\tvar x = 100\n\tvar y = 200"));

        // 3. replace_lines edits exact 1-based inclusive line range cleanly
        let (ok3, msg3) = execute_worker_tool(
            &dir,
            &dir,
            "replace_lines",
            &json!({
                "path": "game.gd",
                "start_line": 4,
                "end_line": 4,
                "new_text": "\tvar sum = x + y\n\treturn sum"
            }),
            None,
        );
        assert!(ok3, "replace_lines should succeed: {msg3}");
        assert!(msg3.contains("Resulting lines"), "replace_lines should include post-edit preview: {msg3}");
        let after3 = std::fs::read_to_string(dir.join("game.gd")).unwrap();
        assert!(after3.contains("\tvar sum = x + y\n\treturn sum"));

        // 3a. No-op replace_lines must fail fast instead of looping
        let (ok_noop, msg_noop) = execute_worker_tool(
            &dir,
            &dir,
            "replace_lines",
            &json!({
                "path": "game.gd",
                "start_line": 4,
                "end_line": 5,
                "new_text": "\tvar sum = x + y\n\treturn sum"
            }),
            None,
        );
        assert!(!ok_noop && msg_noop.contains("NO-OP"), "no-op edit must be rejected: {msg_noop}");

        // 3b. replace_lines supports EOF append (`start_line == total+1, end_line == total`)
        let total_l = after3.lines().count();
        let (ok3b, msg3b) = execute_worker_tool(
            &dir,
            &dir,
            "replace_lines",
            &json!({
                "path": "game.gd",
                "start_line": total_l + 1,
                "end_line": total_l,
                "new_text": "\nfunc bar() -> int:\n\treturn 42"
            }),
            None,
        );
        assert!(ok3b, "EOF append via replace_lines should succeed: {msg3b}");
        let after3b = std::fs::read_to_string(dir.join("game.gd")).unwrap();
        assert!(after3b.contains("func bar() -> int:"));

        // 4. Missing old_text returns actionable closest-line hint + replace_lines tip
        let (ok4, err4) = execute_worker_tool(
            &dir,
            &dir,
            "patch_file",
            &json!({
                "path": "game.gd",
                "old_text": "var sum = x + y\nnonexistent_line()",
                "new_text": "nope"
            }),
            None,
        );
        assert!(!ok4);
        assert!(err4.contains("replace_lines") && err4.contains("L4"), "expected hint: {err4}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn derives_readable_work_order_titles_and_extracts_verify_error_context() {
        assert_eq!(
            derive_work_order_title("Custom Title", &["a.ts".into()], "Create b.ts"),
            "Custom Title"
        );
        assert_eq!(
            derive_work_order_title(
                "Offloaded Task",
                &["tests/run_sim_tests.gd".into()],
                "Add edge case checks in run_sim_tests.gd"
            ),
            "Add tests/run_sim_tests.gd"
        );
        assert_eq!(
            derive_work_order_title("Offloaded Task", &[], "### Fix save resume serialization bug"),
            "Fix save resume serialization bug"
        );

        let dir = std::env::temp_dir().join(format!("equinox_r9_ctx_{}", Uuid::new_v4()));
        let tests_dir = dir.join("tests");
        std::fs::create_dir_all(&tests_dir).unwrap();
        let gd_path = tests_dir.join("run_sim_tests.gd");
        let mut lines = Vec::new();
        for i in 1..=25 {
            if i == 15 {
                lines.push("for in bad_syntax:".to_string());
            } else {
                lines.push(format!("var line_{i}: int = {i}"));
            }
        }
        std::fs::write(&gd_path, lines.join("\n")).unwrap();
        let verify_out = "SCRIPT ERROR: Parse Error: Expected loop variable name\n   at: GDScript::reload (res://tests/run_sim_tests.gd:15)\n   at: ../outside.gd:3";
        let ctx = extract_verify_error_context_snippet(
            &dir,
            Some(&dir),
            verify_out,
            &["tests/run_sim_tests.gd".into()],
        )
        .expect("should extract Godot res:// snippet");
        assert!(ctx.contains("[tests/run_sim_tests.gd:15]"));
        assert!(ctx.contains(">>> 15: for in bad_syntax:"));
        assert!(ctx.contains("    7: var line_7: int = 7"));
        assert!(ctx.contains("    23: var line_23: int = 23"));
        assert!(!ctx.contains("outside.gd"), "parent-dir traversal must be ignored!");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Strips accidental `read_file` line-number prefixes (`"42: code"`) ONLY when every
/// non-empty line in `text` begins with `<digits>: `.
fn strip_read_file_line_prefixes(text: &str) -> String {
    let non_empty: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if non_empty.is_empty() {
        return text.to_string();
    }
    let all_prefixed = non_empty.iter().all(|l| {
        let t = l.trim_start();
        if let Some((num, _rest)) = t.split_once(": ") {
            !num.is_empty() && num.chars().all(|c| c.is_ascii_digit())
        } else {
            false
        }
    });
    if !all_prefixed {
        return text.to_string();
    }
    let trailing_nl = text.ends_with('\n');
    let mut out = text
        .lines()
        .map(|l| {
            let t = l.trim_start();
            if let Some((num, rest)) = t.split_once(": ") {
                if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
                    return rest;
                }
            }
            l
        })
        .collect::<Vec<_>>()
        .join("\n");
    if trailing_nl {
        out.push('\n');
    }
    out
}

/// 3-tier resilient patcher for local models:
/// - Tier 1: Exact LF-normalized match (unique).
/// - Tier 2: Strip accidental `read_file` `"42: "` prefixes and retry exact match.
/// - Tier 3: Indentation/whitespace-tolerant sliding-window line match (ONLY when unique!).
/// Returns actionable error with closest line numbers + `replace_lines` tip on mismatch.
fn apply_resilient_patch(
    raw_content: &str,
    old_text: &str,
    new_text: &str,
    rel: &str,
) -> std::result::Result<(String, &'static str), String> {
    let uses_crlf = raw_content.contains("\r\n");
    let ends_with_nl = raw_content.ends_with('\n');
    let norm_content = raw_content.replace("\r\n", "\n");
    let norm_old_raw = old_text.replace("\r\n", "\n");
    let norm_new_raw = new_text.replace("\r\n", "\n");

    let finalize = |mut s: String| -> String {
        if uses_crlf {
            s = s.replace('\n', "\r\n");
        }
        s
    };

    // Tier 1: exact match
    let c1 = norm_content.matches(&norm_old_raw).count();
    if c1 == 1 {
        return Ok((finalize(norm_content.replacen(&norm_old_raw, &norm_new_raw, 1)), "exact"));
    }
    if c1 > 1 {
        return Err(format!(
            "old_text matched {c1} times in {rel}; supply more context or use `replace_lines(path, start_line, end_line, new_text)`."
        ));
    }

    // Tier 2: strip accidental `read_file` line-number prefixes
    let stripped_old = strip_read_file_line_prefixes(&norm_old_raw);
    let stripped_new = strip_read_file_line_prefixes(&norm_new_raw);
    if stripped_old != norm_old_raw {
        let c2 = norm_content.matches(&stripped_old).count();
        if c2 == 1 {
            return Ok((
                finalize(norm_content.replacen(&stripped_old, &stripped_new, 1)),
                "stripped-line-numbers",
            ));
        }
        if c2 > 1 {
            return Err(format!(
                "old_text matched {c2} times in {rel}; supply more context or use `replace_lines`."
            ));
        }
    }

    // Tier 3: line-trimmed sliding-window unique match (recovers tab vs space indentation drift)
    let file_lines: Vec<&str> = norm_content.lines().collect();
    let old_lines: Vec<&str> = stripped_old.lines().collect();
    if !old_lines.is_empty() && old_lines.len() <= file_lines.len() {
        let trimmed_old: Vec<&str> = old_lines.iter().map(|l| l.trim()).collect();
        let mut match_starts: Vec<usize> = Vec::new();
        for start in 0..=(file_lines.len() - old_lines.len()) {
            let matches = trimmed_old
                .iter()
                .enumerate()
                .all(|(k, ol)| file_lines[start + k].trim() == *ol);
            if matches {
                match_starts.push(start);
            }
        }
        if match_starts.len() == 1 {
            let start = match_starts[0];
            let end = start + old_lines.len();
            let mut out_lines: Vec<String> = file_lines.iter().map(|s| (*s).to_string()).collect();
            let rep_lines: Vec<String> = if stripped_new.is_empty() {
                Vec::new()
            } else {
                stripped_new.lines().map(String::from).collect()
            };
            out_lines.splice(start..end, rep_lines);
            let mut updated = out_lines.join("\n");
            if ends_with_nl && !updated.ends_with('\n') {
                updated.push('\n');
            }
            return Ok((finalize(updated), "whitespace-tolerant"));
        }
        if match_starts.len() > 1 {
            let line_list: Vec<String> = match_starts.iter().take(4).map(|i| format!("L{}", i + 1)).collect();
            return Err(format!(
                "old_text matched {} places ({}) in {rel}; use `replace_lines(path, start_line, end_line, new_text)` with exact lines from `read_file`.",
                match_starts.len(),
                line_list.join(", ")
            ));
        }
    }

    // Actionable error with closest matching line hints
    let first_anchor = stripped_old
        .lines()
        .map(str::trim)
        .find(|l| l.len() >= 4)
        .unwrap_or("");
    let closest: Vec<String> = if first_anchor.is_empty() {
        Vec::new()
    } else {
        file_lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.trim().contains(first_anchor))
            .take(4)
            .map(|(i, _)| format!("L{}", i + 1))
            .collect()
    };
    let hint = if closest.is_empty() {
        String::new()
    } else {
        format!(" Closest lines matching anchor: {}.", closest.join(", "))
    };
    Err(format!(
        "old_text not found in {rel}.{hint} Tip: call `read_file` and use `replace_lines(path, start_line, end_line, new_text)` (or `write_file` for small files <= 250 lines)."
    ))
}

#[cfg(test)]
mod cycle7_verify_tests {
    use super::*;

    #[test]
    fn run_verify_rejects_worker_command_override_when_verify_cmd_is_configured() {
        let tmp = std::env::temp_dir();
        let args = json!({ "command": "echo fake_pass" });
        let (ok, out) = execute_worker_tool(&tmp, &tmp, "run_verify", &args, Some("cargo test"));
        assert!(!ok, "Worker override must NOT pass when verify_cmd is configured");
        assert!(out.contains("Override rejected"), "Expected explicit override rejection, got: {out}");
    }

    #[test]
    fn cycle14_windows_reserved_names_and_readonly_worktree_diff() {
        let tmp = std::env::temp_dir().join(format!("eq_c14_sec_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        assert!(
            resolve_safe_path_with_repo(&tmp, Some(&tmp), "NUL", true).is_err(),
            "NUL must be rejected"
        );
        assert!(
            resolve_safe_path_with_repo(&tmp, Some(&tmp), "sub/CON.txt", true).is_err(),
            "CON.txt must be rejected"
        );
        assert!(
            resolve_safe_path_with_repo(&tmp, Some(&tmp), "COM1.log", true).is_err(),
            "COM1.log must be rejected"
        );

        // H13-04: Read-only worktree diff MUST capture untracked files WITHOUT mutating `.git/index`!
        let _ = Command::new("git").args(["-C", tmp.to_str().unwrap(), "init"]).output();
        let _ = Command::new("git").args(["-C", tmp.to_str().unwrap(), "config", "user.email", "t@eq.local"]).output();
        let _ = Command::new("git").args(["-C", tmp.to_str().unwrap(), "config", "user.name", "Eq Test"]).output();
        std::fs::write(tmp.join("a.txt"), "hello\n").unwrap();
        let _ = Command::new("git").args(["-C", tmp.to_str().unwrap(), "add", "a.txt"]).output();
        let _ = Command::new("git").args(["-C", tmp.to_str().unwrap(), "commit", "-m", "init"]).output();
        std::fs::write(tmp.join("new_untracked.txt"), "brand new\n").unwrap();

        let idx_before = std::fs::read(tmp.join(".git").join("index")).unwrap();
        let diff_bytes = capture_worktree_diff_bytes_readonly(&tmp).unwrap();
        let idx_after = std::fs::read(tmp.join(".git").join("index")).unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
        assert_eq!(idx_before, idx_after, "Read-only diff capture MUST NOT mutate .git/index!");
        let diff_str = String::from_utf8_lossy(&diff_bytes);
        assert!(diff_str.contains("new_untracked.txt") && diff_str.contains("+brand new"), "Read-only diff should include untracked file:\n{diff_str}");
    }

    #[test]
    fn cycle16_hardlink_containment_completeness_and_repetition_detector() {
        // C15-02 + H15-04: Hard link pointing outside workspace MUST be blocked before truncation or preload read!
        let base = std::env::temp_dir().join(format!("eq_c16_hl_{}", uuid::Uuid::new_v4().simple()));
        let ws = base.join("ws");
        let outside = base.join("outside.txt");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(&outside, "SECRET_OUTSIDE_CONTENT").unwrap();
        let link_in_ws = ws.join("escape.txt");
        if std::fs::hard_link(&outside, &link_in_ws).is_ok() {
            let canon_link = std::fs::canonicalize(&link_in_ws).unwrap();
            let write_res = write_file_contained(&ws, &canon_link, "OVERWRITTEN");
            assert!(write_res.is_err(), "Hard-linked file write MUST be rejected before truncate!");
            assert_eq!(
                std::fs::read_to_string(&outside).unwrap(),
                "SECRET_OUTSIDE_CONTENT",
                "Outside hard-linked file MUST remain completely intact!"
            );
            let read_res = read_file_contained_bounded(&ws, None, "escape.txt", 4096).unwrap();
            assert!(read_res.is_none(), "Hard-linked preload read MUST be rejected!");
        }
        let _ = std::fs::remove_dir_all(&base);

        // M15-05: 2 required non-test files with 1 missing MUST count as incomplete!
        assert!(files_hint_is_incomplete(
            &["a.rs".into(), "b.rs".into()],
            &["b.rs".into()],
            &[]
        ));
        assert!(!files_hint_is_incomplete(
            &["a.rs".into(), "b.rs".into()],
            &[],
            &[]
        ));

        // Empirical GPU repetition-loop detector & summary sanitizer
        let spam = "THOUGHT: The test failed due to a syntax error.\n\n".repeat(8);
        assert!(is_degenerate_repetition(&spam));
        let cleaned = sanitize_worker_summary(&spam);
        assert!(cleaned.len() < 420 && cleaned.contains("trimmed"));
    }

    #[test]
    fn track1_notfound_distinct_from_blocked_and_command_not_found() {
        let dir = std::env::temp_dir().join(format!("eq_track1_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let (ok_nf, msg_nf) = execute_worker_tool(
            &dir,
            &dir,
            "read_file",
            &json!({"path": "missing_new.gd"}),
            None,
        );
        assert!(!ok_nf);
        assert!(msg_nf.contains("does not exist yet"), "Expected NotFound message, got: {msg_nf}");
        assert!(!msg_nf.contains("Blocked or unreadable"));

        // Binary/NUL file must STILL report Blocked or unreadable!
        std::fs::write(dir.join("bin.dat"), b"abc\0def").unwrap();
        let (ok_bin, msg_bin) = execute_worker_tool(
            &dir,
            &dir,
            "read_file",
            &json!({"path": "bin.dat"}),
            None,
        );
        assert!(!ok_bin);
        assert!(msg_bin.contains("Blocked or unreadable"), "Expected Blocked message, got: {msg_bin}");

        assert!(is_command_not_found_output("luau: The term 'luau' is not recognized as a name of a cmdlet"));
        assert!(is_command_not_found_output("bash: foo: command not found"));
        assert!(!is_command_not_found_output("assertion failed: expected 2 got 3"));

        // Worktree overlay syncs uncommitted/untracked files_hint cleanly into isolated worktree baseline.
        let wt_root = dir.join("_wts");
        let run_git = |cwd: &Path, args: &[&str]| {
            let o = Command::new("git").arg("-C").arg(cwd).args(args).output().unwrap();
            assert!(o.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&o.stderr));
        };
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q"]);
        run_git(&repo, &["config", "user.email", "t@equinox.local"]);
        run_git(&repo, &["config", "user.name", "Equinox Test"]);
        std::fs::write(repo.join("base.txt"), "v1\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-q", "-m", "init"]);

        // Create uncommitted untracked file & modify tracked file in main repo
        std::fs::write(repo.join("untracked.gd"), "extends Node\nvar x = 1\n").unwrap();
        std::fs::write(repo.join("base.txt"), "v2-dirty\n").unwrap();
        let (wt, _branch) = create_git_worktree_in_root(&repo, &wt_root, "wo_ov_test").unwrap();
        let synced = overlay_dirty_hint_files_into_worktree(
            &repo,
            &repo,
            &wt,
            &wt,
            &["untracked.gd".into(), "base.txt".into()],
        )
        .unwrap();
        assert_eq!(synced.len(), 2);
        assert_eq!(std::fs::read_to_string(wt.join("untracked.gd")).unwrap(), "extends Node\nvar x = 1\n");
        assert_eq!(std::fs::read_to_string(wt.join("base.txt")).unwrap(), "v2-dirty\n");
        // Baseline diff BEFORE worker edits must be empty!
        let before_diff = capture_full_worktree_diff_bytes(&wt).unwrap();
        assert!(before_diff.is_empty(), "Overlay baseline must commit cleanly so pre-edit diff is empty");
        // Worker edit on overlaid file must appear ONLY as incremental diff!
        std::fs::write(wt.join("base.txt"), "v3-worker\n").unwrap();
        let after_diff = String::from_utf8_lossy(&capture_full_worktree_diff_bytes(&wt).unwrap()).to_string();
        assert!(after_diff.contains("-v2-dirty") && after_diff.contains("+v3-worker"));

        cleanup_git_worktree(&repo, &wt, Some("equinox/wo_ov_test"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cycle18_short_repetition_binary_digest_peer_snapshot_and_index_safe_diff() {
        // L17-01 + L17-03: Documented short single-paragraph example with filename dot MUST be detected!
        let short_loop = "I will patch math.mjs now. ".repeat(3);
        assert!(
            is_degenerate_repetition(&short_loop),
            "81-byte single-paragraph loop containing `math.mjs` MUST be detected!"
        );
        let short_ok = "I will patch math.mjs now. ".repeat(2);
        assert!(!is_degenerate_repetition(&short_ok));

        // C17-CL-H01 + H17-02 + H17-03: Real temp Git repo with binary untracked file + newly dirty file!
        let dir = std::env::temp_dir().join(format!("eq_c18_peer_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let run_git_ok = |args: &[&str]| {
            let o = Command::new("git").arg("-C").arg(&dir).args(args).output().unwrap();
            assert!(o.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&o.stderr));
        };
        run_git_ok(&["init", "-q"]);
        run_git_ok(&["config", "user.email", "test@equinox.local"]);
        run_git_ok(&["config", "user.name", "Equinox Test"]);
        std::fs::write(dir.join("app.ts"), "export const x = 1;\n").unwrap();
        run_git_ok(&["add", "."]);
        run_git_ok(&["commit", "-q", "-m", "init"]);

        // Write a binary file (contains NUL bytes!) + edit hinted file
        std::fs::write(dir.join("app.ts"), "export const x = 2;\n").unwrap();
        let bin_path = dir.join("icon.png");
        std::fs::write(&bin_path, &[0x89, 0x50, 0x4E, 0x47, 0x00, 0x01, 0x02, 0x03]).unwrap();

        // Binary-safe digest succeeds and detects 1-byte mutation
        let mut scope_bin = HashSet::new();
        scope_bin.insert("app.ts".to_string());
        scope_bin.insert("icon.png".to_string());
        let d1 = compute_touched_files_digest(&dir, &scope_bin).expect("binary file digest must succeed");
        std::fs::write(&bin_path, &[0x89, 0x50, 0x4E, 0x47, 0x00, 0x01, 0x02, 0xFF]).unwrap();
        let d2 = compute_touched_files_digest(&dir, &scope_bin).expect("mutated binary digest must succeed");
        assert_ne!(d1, d2, "1-byte binary mutation MUST change digest!");

        // H17-02: Peer snapshot reconciles `files_hint` WITH full observed dirty set AND detects new dirty files!
        let snap1 = capture_peer_in_place_snapshot(&dir, &["app.ts".into()], true).unwrap();
        assert!(snap1.scope.contains(&"app.ts".to_string()));
        assert!(snap1.scope.contains(&"icon.png".to_string()));
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        std::fs::write(dir.join("nested/extra.ts"), "export const y = 9;\n").unwrap();
        let snap2 = capture_peer_in_place_snapshot(&dir, &["app.ts".into()], true).unwrap();
        assert_ne!(snap1, snap2, "Newly dirty unhinted file MUST change peer snapshot!");
        assert!(snap2.scope.contains(&"nested/extra.ts".to_string()));

        // H17-03: Index-preserving scoped in-place diff includes untracked text + binary WITHOUT `git add -N`!
        let diff_scope: HashSet<String> = snap2.scope.iter().cloned().collect();
        let diff = capture_scoped_in_place_diff(&dir, &diff_scope).unwrap();
        assert!(diff.contains("Binary files /dev/null and b/icon.png differ"));
        assert!(diff.contains("+export const y = 9;"));
        let status_after = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["status", "--porcelain=v1"])
            .output()
            .unwrap();
        let status_txt = String::from_utf8_lossy(&status_after.stdout);
        assert!(
            !status_txt.lines().any(|l| l.starts_with(" A ") || l.starts_with("A  ")),
            "In-place diff MUST NOT mutate git index via `git add -N`! got:\n{status_txt}"
        );

        // H18-02: Verbatim Git path preservation — `" a.ts"` MUST NOT collapse into `"a.ts"`!
        std::fs::write(dir.join("a.ts"), "export const plain = 1;\n").unwrap();
        std::fs::write(dir.join(" a.ts"), "export const spaced = 1;\n").unwrap();
        let snap_space1 = capture_peer_in_place_snapshot(&dir, &[], true).unwrap();
        assert!(
            snap_space1.scope.contains(&" a.ts".to_string()),
            "Leading-space filename MUST be preserved verbatim in peer scope: {:?}",
            snap_space1.scope
        );
        assert!(snap_space1.scope.contains(&"a.ts".to_string()));
        std::fs::write(dir.join(" a.ts"), "export const spaced = 2;\n").unwrap();
        let snap_space2 = capture_peer_in_place_snapshot(&dir, &[], true).unwrap();
        assert_ne!(
            snap_space1.digest, snap_space2.digest,
            "Mutating ` a.ts` MUST change digest independently of `a.ts`!"
        );

        // H18-05: Streaming aggregate byte budget fails closed even when every single file is tiny
        let mut agg_scope = HashSet::new();
        agg_scope.insert("a.ts".to_string());
        agg_scope.insert(" a.ts".to_string());
        agg_scope.insert("app.ts".to_string());
        assert!(
            compute_touched_files_digest_with_limits(&dir, &agg_scope, 1024, 1024).is_some(),
            "Aggregate digest within total byte budget must succeed"
        );
        assert!(
            compute_touched_files_digest_with_limits(&dir, &agg_scope, 1024, 30).is_none(),
            "Aggregate digest exceeding total byte budget MUST fail closed (None)!"
        );

        // M19-01: `--literal-pathspecs` ensures untracked `[a]pi.rs` is NOT mistaken for tracked `api.rs`!
        std::fs::write(dir.join("api.rs"), "pub fn tracked() {}\n").unwrap();
        assert!(Command::new("git").arg("-C").arg(&dir).args(["add", "api.rs"]).output().unwrap().status.success());
        assert!(Command::new("git").arg("-C").arg(&dir).args(["commit", "-q", "-m", "track api"]).output().unwrap().status.success());
        std::fs::write(dir.join("[a]pi.rs"), "pub fn literal_brackets() {}\n").unwrap();
        let mut bracket_scope = HashSet::new();
        bracket_scope.insert("[a]pi.rs".to_string());
        let bracket_diff = capture_scoped_in_place_diff(&dir, &bracket_scope).unwrap();
        assert!(
            bracket_diff.contains("+pub fn literal_brackets() {}"),
            "Untracked `[a]pi.rs` MUST NOT be mistaken for tracked `api.rs` via glob pathspec! got:\n{bracket_diff}"
        );

        // H18-01 + H19-01: Distinguish confirmed non-Git directory (`NotAGitRepo`) from corrupt `.git` (`Err`)!
        let non_git_dir = std::env::temp_dir().join(format!(
            "eqx_nongit_c20_{}",
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&non_git_dir).unwrap();
        assert_eq!(
            detect_git_toplevel(&non_git_dir).unwrap(),
            GitRepoState::NotAGitRepo,
            "Genuine non-Git directory must return NotAGitRepo"
        );
        assert!(
            capture_peer_in_place_snapshot(&non_git_dir, &[], true).is_err(),
            "Git discovery failure MUST return Err so peer runs fail closed!"
        );
        let corrupt_git_dir = std::env::temp_dir().join(format!(
            "eqx_corrupt_git_c20_{}",
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&corrupt_git_dir).unwrap();
        std::fs::write(corrupt_git_dir.join(".git"), "gitdir: /nonexistent/corrupt/path\n").unwrap();
        assert!(
            detect_git_toplevel(&corrupt_git_dir).is_err(),
            "Corrupt `.git` MUST fail closed (`Err`) instead of degrading to NotAGitRepo!"
        );
        // H20-01: In-place escalation preflight MUST reject corrupt `.git` BEFORE provider execution!
        let corrupt_wo = WorkOrder {
            id: "wo_c21_corrupt_esc".into(),
            requested_by: "claude".into(),
            assigned_engine: "local".into(),
            repo_path: corrupt_git_dir.to_string_lossy().to_string(),
            title: "Corrupt escalation test".into(),
            spec: "noop".into(),
            files_hint: vec![],
            verify_cmd: None,
            use_worktree: false,
            status: "failed".into(),
            worktree_path: None,
            branch_name: None,
            steps_taken: 1,
            max_steps: 4,
            summary: None,
            git_diff: None,
            diff_lines_added: 0,
            diff_lines_removed: 0,
            verify_passed: Some(false),
            verify_output: None,
            local_tokens_in: 0,
            local_tokens_out: 0,
            frontier_tokens_saved: 0,
            duration_ms: 0,
            error: None,
            created_at: Utc::now().to_rfc3339(),
            started_at: None,
            finished_at: None,
            quality_score: 0,
            local_model: "rnj-1:latest".into(),
            local_model_label: None,
            task_category: "tests".into(),
            verified_patch_sha256: None,
            failure_category: None,
            audit_report: None,
            escalate_to: Some("codex".into()),
            tool_errors: 0,
        };
        assert!(
            preflight_escalation_target(&corrupt_wo).is_err(),
            "In-place escalation preflight MUST fail closed on corrupt `.git` before provider invocation!"
        );
        // M20-03 + M21-03: Unborn repo diff against empty tree captures BOTH staged-only AND staged+unstaged additions!
        let unborn_dir = std::env::temp_dir().join(format!(
            "eqx_unborn_c22_{}",
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&unborn_dir).unwrap();
        assert!(Command::new("git").arg("-C").arg(&unborn_dir).args(["init", "-q"]).output().unwrap().status.success());
        assert_eq!(has_git_head(&unborn_dir).unwrap(), false, "Unborn git repo must return Ok(false)");
        assert!(has_git_head(&corrupt_git_dir).is_err(), "Corrupt `.git` must fail closed in has_git_head!");
        std::fs::write(unborn_dir.join("staged_only.rs"), "pub fn staged_only() {}\n").unwrap();
        std::fs::write(unborn_dir.join("staged_plus.rs"), "pub fn staged_v1() {}\n").unwrap();
        assert!(Command::new("git").arg("-C").arg(&unborn_dir).args(["add", "staged_only.rs", "staged_plus.rs"]).output().unwrap().status.success());
        std::fs::write(unborn_dir.join("staged_plus.rs"), "pub fn staged_v1() {}\npub fn unstaged_v2() {}\n").unwrap();
        let mut unborn_scope = HashSet::new();
        unborn_scope.insert("staged_only.rs".to_string());
        unborn_scope.insert("staged_plus.rs".to_string());
        let unborn_diff = capture_scoped_in_place_diff(&unborn_dir, &unborn_scope).unwrap();
        assert!(
            unborn_diff.contains("+pub fn staged_only() {}"),
            "Unborn repo MUST capture staged-only additions! got:\n{unborn_diff}"
        );
        assert!(
            unborn_diff.contains("+pub fn unstaged_v2() {}"),
            "Unborn repo MUST capture staged+unstaged additions! got:\n{unborn_diff}"
        );

        // H21-02 + L22-03: Deleting `.git` link inside a registered worktree makes it prunable/stale -> MUST fail closed!
        // Isolated under a unique temp root & UUID id so parallel/interrupted test runs can NEVER collide under ~/.equinox!
        let wt_temp_root = dir.join("wt_isolated_root");
        let unique_wt_id = format!("wo_c23_wt_{}", &Uuid::new_v4().simple().to_string()[..10]);
        let (wt_path, wt_branch) = create_git_worktree_in_root(&dir, &wt_temp_root, &unique_wt_id).unwrap();
        assert!(
            validate_registered_git_worktree(&dir, &wt_path, Some(&wt_branch)).is_ok(),
            "Healthy registered worktree must pass identity validation"
        );
        std::fs::remove_file(wt_path.join(".git")).unwrap();
        assert!(
            validate_registered_git_worktree(&dir, &wt_path, Some(&wt_branch)).is_err(),
            "Substituted/prunable worktree missing `.git` link MUST fail closed!"
        );
        let _ = std::fs::remove_dir_all(&wt_temp_root);
        let _ = Command::new("git").arg("-C").arg(&dir).args(["worktree", "prune"]).output();

        // H20-01 + M22-01 end-to-end: Full `escalate_work_order` rejects corrupt `.git` BEFORE invoking provider,
        // persists `status=failed` + `failure_category=Infrastructure` in SQLite, emits SSE, AND surfaces
        // the authoritative escalation error ahead of any stale local summary!
        let esc_db = Db::open(&dir.join("c22_esc.db")).unwrap();
        let mut corrupt_with_summary = corrupt_wo.clone();
        corrupt_with_summary.summary = Some("stale local summary".into());
        esc_db.insert_work_order(&corrupt_with_summary).unwrap();
        let (esc_tx, mut esc_rx) = broadcast::channel(8);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let esc_res = rt.block_on(escalate_work_order(
            &esc_db,
            &EquinoxConfig::default(),
            &esc_tx,
            &corrupt_with_summary.id,
            "sentinel_provider_must_never_run",
        ));
        assert!(esc_res.is_err(), "Corrupt `.git` escalation must fail closed end-to-end");
        let err_s = format!("{:?}", esc_res.unwrap_err());
        assert!(
            !err_s.contains("Unsupported subscription CLI provider"),
            "Preflight MUST reject BEFORE provider invocation! err={err_s}"
        );
        let persisted_esc = esc_db.get_work_order(&corrupt_with_summary.id).unwrap().unwrap();
        assert_eq!(persisted_esc.status, "failed");
        assert_eq!(persisted_esc.failure_category, Some(WorkOrderFailureCategory::Infrastructure));
        let auth_outcome = authoritative_work_order_outcome(&persisted_esc);
        assert!(
            auth_outcome.starts_with("FAILED:") && auth_outcome.contains("estado Git indeterminado"),
            "M22-01: Authoritative escalation failure MUST lead over stale prior summary! got: {auth_outcome}"
        );
        assert!(auth_outcome.contains("(prior summary: stale local summary)"));
        assert!(!is_worktree_apply_eligible(&persisted_esc));
        let sse_ev = esc_rx.try_recv().expect("SSE failed update must be emitted");
        assert!(sse_ev.contains("\"status\":\"failed\""));

        // M22-02 + M23-04 end-to-end: In-place escalation where provider removes `.git` during execution MUST
        // fail closed as `failed`/`Infrastructure` instead of silently accepting `escalated` with `git_diff=None`!
        // M23-04 safety containment: Guarded by a unique fixture sentinel file AND uses a reversible
        // `.git` rename (NEVER recursive deletion on CWD!) so even a broken `current_dir` cannot harm real repos.
        let inplace_git_dir = std::env::temp_dir().join(format!("eqx_m22_inplace_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&inplace_git_dir).unwrap();
        assert!(Command::new("git").arg("-C").arg(&inplace_git_dir).args(["init", "-q"]).output().unwrap().status.success());
        let _ = Command::new("git").arg("-C").arg(&inplace_git_dir).args(["config", "user.email", "test@equinox.local"]).output();
        let _ = Command::new("git").arg("-C").arg(&inplace_git_dir).args(["config", "user.name", "Equinox Test"]).output();
        std::fs::write(inplace_git_dir.join("app.rs"), "pub fn v1() {}\n").unwrap();
        assert!(Command::new("git").arg("-C").arg(&inplace_git_dir).args(["add", "."]).output().unwrap().status.success());
        assert!(Command::new("git").arg("-C").arg(&inplace_git_dir).args(["commit", "-q", "-m", "init"]).output().unwrap().status.success());

        let sentinel_name = format!(".equinox_fixture_sentinel_{}", Uuid::new_v4().simple());
        let moved_git_name = format!(".git_hidden_{}", &Uuid::new_v4().simple().to_string()[..8]);
        std::fs::write(inplace_git_dir.join(&sentinel_name), "fixture-only").unwrap();
        let canon_inplace = std::fs::canonicalize(&inplace_git_dir).unwrap();
        let canon_inplace_str = canon_inplace.to_string_lossy().to_string();
        let expected_cwd_win = canon_inplace_str
            .strip_prefix(r"\\?\")
            .unwrap_or(&canon_inplace_str)
            .to_string();

        // L24-01: Verify BOTH expected canonical working directory AND unique sentinel file,
        // propagate rename failures on BOTH Windows AND Unix (`|| exit 97`), and restore `.git`
        // via an RAII guard BEFORE any panicking assertion!
        #[cfg(windows)]
        let hide_git_provider = {
            let p = dir.join("mock_hide_git.cmd");
            std::fs::write(
                &p,
                format!(
                    "@echo off\r\nif /i not \"%CD%\"==\"{expected_cwd_win}\" exit /b 96\r\nif not exist \"{sentinel_name}\" exit /b 99\r\nattrib -h -s -r \".git\" >nul 2>&1\r\nren \".git\" \"{moved_git_name}\" || exit /b 97\r\necho provider reports success\r\n"
                ),
            )
            .unwrap();
            p
        };
        #[cfg(unix)]
        let hide_git_provider = {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.join("mock_hide_git.sh");
            std::fs::write(
                &p,
                format!(
                    "#!/bin/sh\n[ \"$(pwd -P)\" = \"{canon_inplace_str}\" ] || exit 96\n[ -f \"{sentinel_name}\" ] || exit 99\n[ -d \".git\" ] || exit 98\nmv .git \"{moved_git_name}\" || exit 97\necho 'provider reports success'\n"
                ),
            )
            .unwrap();
            let mut perms = std::fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&p, perms).unwrap();
            p
        };
        let _ = (&expected_cwd_win, &canon_inplace_str);
        struct RestoreMovedGitGuard {
            moved: PathBuf,
            orig: PathBuf,
        }
        impl Drop for RestoreMovedGitGuard {
            fn drop(&mut self) {
                if self.moved.exists() && !self.orig.exists() {
                    let _ = std::fs::rename(&self.moved, &self.orig);
                }
            }
        }
        let mut del_cfg = EquinoxConfig::default();
        del_cfg.providers.claude_bin = hide_git_provider.to_string_lossy().to_string();
        let mut inplace_wo = corrupt_wo.clone();
        inplace_wo.id = "wo_m22_inplace_del".into();
        inplace_wo.repo_path = inplace_git_dir.to_string_lossy().to_string();
        inplace_wo.use_worktree = false;
        inplace_wo.worktree_path = None;
        inplace_wo.branch_name = None;
        esc_db.insert_work_order(&inplace_wo).unwrap();

        let (esc2_tx, mut esc2_rx) = broadcast::channel(8);
        let inplace_res = {
            let _restore_guard = RestoreMovedGitGuard {
                moved: inplace_git_dir.join(&moved_git_name),
                orig: inplace_git_dir.join(".git"),
            };
            let res = rt.block_on(escalate_work_order(
                &esc_db,
                &del_cfg,
                &esc2_tx,
                &inplace_wo.id,
                "claude",
            ));
            // Explicitly restore `.git` before assertions (guard also restores on panic!)
            if inplace_git_dir.join(&moved_git_name).exists() {
                std::fs::rename(inplace_git_dir.join(&moved_git_name), inplace_git_dir.join(".git")).unwrap();
            }
            res
        };
        assert!(
            inplace_res.is_err(),
            "M22-02: In-place escalation losing `.git` metadata MUST fail closed!"
        );
        let persisted_inplace = esc_db.get_work_order(&inplace_wo.id).unwrap().unwrap();
        assert_eq!(persisted_inplace.status, "failed");
        assert_eq!(persisted_inplace.failure_category, Some(WorkOrderFailureCategory::Infrastructure));
        assert!(persisted_inplace.git_diff.is_none());
        let inplace_outcome = authoritative_work_order_outcome(&persisted_inplace);
        assert!(
            inplace_outcome.starts_with("FAILED:") && inplace_outcome.contains("perdeu metadados `.git`"),
            "M22-01 + M22-02: Authoritative `.git`-loss error must lead over provider stdout! got: {inplace_outcome}"
        );
        assert!(inplace_outcome.contains("provider reports success"));
        let mut saw_failed_sse = false;
        while let Ok(ev) = esc2_rx.try_recv() {
            if ev.contains("\"status\":\"failed\"") {
                saw_failed_sse = true;
            }
        }
        assert!(saw_failed_sse, "SSE failed event must be emitted on post-provider identity loss");

        // M23-01: Sibling linked worktree administrative directory substitution MUST fail closed!
        let sib_root = dir.join("wt_sib_root");
        let sib_id_a = format!("wo_sib_a_{}", &Uuid::new_v4().simple().to_string()[..8]);
        let sib_id_b = format!("wo_sib_b_{}", &Uuid::new_v4().simple().to_string()[..8]);
        let (sib_wt_a, _) = create_git_worktree_in_root(&inplace_git_dir, &sib_root, &sib_id_a).unwrap();
        let (sib_wt_b, _) = create_git_worktree_in_root(&inplace_git_dir, &sib_root, &sib_id_b).unwrap();
        let pre_sib_a = capture_escalation_git_identity(&sib_wt_a).unwrap();
        assert!(
            verify_in_place_escalation_git_identity(&sib_wt_a, &pre_sib_a).is_ok(),
            "Healthy sibling linked worktree must pass identity revalidation"
        );
        let orig_a_git = std::fs::read(sib_wt_a.join(".git")).unwrap();
        let orig_b_git = std::fs::read(sib_wt_b.join(".git")).unwrap();
        std::fs::write(sib_wt_a.join(".git"), &orig_b_git).unwrap();
        let sib_sub_res = verify_in_place_escalation_git_identity(&sib_wt_a, &pre_sib_a);
        std::fs::write(sib_wt_a.join(".git"), &orig_a_git).unwrap();
        assert!(
            sib_sub_res.is_err(),
            "M23-01: Substituting sibling linked worktree admin dir MUST fail closed!"
        );
        let _ = std::fs::remove_dir_all(&sib_root);
        let _ = Command::new("git").arg("-C").arg(&inplace_git_dir).args(["worktree", "prune"]).output();

        // M23-02 (1/3): Existing symbolic HEAD pointing to a branch whose commit object is missing/corrupt
        // MUST fail closed at preflight (NEVER misclassified as an unborn repo)!
        let corrupt_hist_dir = std::env::temp_dir().join(format!("eqx_m23_corrupt_hist_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&corrupt_hist_dir).unwrap();
        assert!(Command::new("git").arg("-C").arg(&corrupt_hist_dir).args(["init", "-q"]).output().unwrap().status.success());
        let _ = Command::new("git").arg("-C").arg(&corrupt_hist_dir).args(["config", "user.email", "test@equinox.local"]).output();
        let _ = Command::new("git").arg("-C").arg(&corrupt_hist_dir).args(["config", "user.name", "Equinox Test"]).output();
        std::fs::write(corrupt_hist_dir.join("f.rs"), "pub fn ok() {}\n").unwrap();
        assert!(Command::new("git").arg("-C").arg(&corrupt_hist_dir).args(["add", "."]).output().unwrap().status.success());
        assert!(Command::new("git").arg("-C").arg(&corrupt_hist_dir).args(["commit", "-q", "-m", "c1"]).output().unwrap().status.success());
        // Corrupt object store cleanly by renaming `.git/objects` aside inside this temp fixture
        std::fs::rename(corrupt_hist_dir.join(".git").join("objects"), corrupt_hist_dir.join(".git").join("objects_missing")).unwrap();
        std::fs::create_dir_all(corrupt_hist_dir.join(".git").join("objects")).unwrap();
        assert!(
            capture_escalation_git_identity(&corrupt_hist_dir).is_err(),
            "M23-02: Corrupt/missing commit objects under symbolic HEAD MUST fail closed, never pass as unborn!"
        );
        let _ = std::fs::remove_dir_all(&corrupt_hist_dir);

        // M23-02 (2/3) + M24-01: Operational reference lookup failure (corrupt `packed-refs` OR
        // non-`refs/heads/` symbolic HEAD) MUST fail closed instead of being misclassified as unborn!
        let unborn_reinit_dir = std::env::temp_dir().join(format!("eqx_m23_unborn_reinit_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&unborn_reinit_dir).unwrap();
        assert!(Command::new("git").arg("-C").arg(&unborn_reinit_dir).args(["init", "-q"]).output().unwrap().status.success());
        let packed_refs_path = unborn_reinit_dir.join(".git").join("packed-refs");
        std::fs::write(&packed_refs_path, "CORRUPT_NOT_A_VALID_SHA refs/heads/broken\n").unwrap();
        assert!(
            capture_escalation_git_identity(&unborn_reinit_dir).is_err(),
            "M24-01: Corrupt `packed-refs` operational lookup error MUST fail closed, never pass as unborn!"
        );
        std::fs::remove_file(&packed_refs_path).unwrap();

        let orig_head = std::fs::read_to_string(unborn_reinit_dir.join(".git").join("HEAD")).unwrap();
        std::fs::write(unborn_reinit_dir.join(".git").join("HEAD"), "ref: refs/tags/not-a-branch\n").unwrap();
        assert!(
            capture_escalation_git_identity(&unborn_reinit_dir).is_err(),
            "M24-01: Symbolic HEAD outside `refs/heads/` MUST fail closed!"
        );

        // L25-03: Chained symbolic references MUST fail closed whether the immediate hop is
        // outside `refs/heads/` (`HEAD -> refs/tags/alias -> refs/heads/missing`) OR inside
        // `refs/heads/` (`HEAD -> refs/heads/alias -> refs/heads/missing`).
        let tag_alias = unborn_reinit_dir.join(".git").join("refs").join("tags").join("alias");
        std::fs::create_dir_all(tag_alias.parent().unwrap()).unwrap();
        std::fs::write(&tag_alias, "ref: refs/heads/missing\n").unwrap();
        std::fs::write(unborn_reinit_dir.join(".git").join("HEAD"), "ref: refs/tags/alias\n").unwrap();
        assert!(
            capture_escalation_git_identity(&unborn_reinit_dir).is_err(),
            "L25-03: Chained symbolic ref `HEAD -> refs/tags/alias -> refs/heads/missing` MUST fail closed!"
        );
        std::fs::remove_file(&tag_alias).unwrap();

        let head_alias = unborn_reinit_dir.join(".git").join("refs").join("heads").join("alias");
        std::fs::create_dir_all(head_alias.parent().unwrap()).unwrap();
        std::fs::write(&head_alias, "ref: refs/heads/missing\n").unwrap();
        std::fs::write(unborn_reinit_dir.join(".git").join("HEAD"), "ref: refs/heads/alias\n").unwrap();
        assert!(
            capture_escalation_git_identity(&unborn_reinit_dir).is_err(),
            "L25-03: Chained symbolic ref `HEAD -> refs/heads/alias -> refs/heads/missing` MUST fail closed!"
        );
        std::fs::remove_file(&head_alias).unwrap();
        std::fs::write(unborn_reinit_dir.join(".git").join("HEAD"), &orig_head).unwrap();

        // Now verify healthy unborn repo succeeds, and wiping+reinitializing at same location fails closed!
        let pre_unborn = capture_escalation_git_identity(&unborn_reinit_dir).unwrap();
        assert!(verify_in_place_escalation_git_identity(&unborn_reinit_dir, &pre_unborn).is_ok());
        std::fs::rename(unborn_reinit_dir.join(".git"), unborn_reinit_dir.join(".git_old")).unwrap();
        assert!(Command::new("git").arg("-C").arg(&unborn_reinit_dir).args(["init", "-q"]).output().unwrap().status.success());
        assert!(
            verify_in_place_escalation_git_identity(&unborn_reinit_dir, &pre_unborn).is_err(),
            "M23-02: Unborn repo wiped and reinitialized at same path MUST fail closed!"
        );
        let _ = std::fs::remove_dir_all(&unborn_reinit_dir);

        // M23-02 (3/3): Same-lineage repository replacement (`.git` swapped with a clone sharing the exact
        // same root commit!) MUST fail closed via `.git` OS filesystem identity change!
        let clone_dir = std::env::temp_dir().join(format!("eqx_m23_clone_{}", Uuid::new_v4().simple()));
        assert!(
            Command::new("git")
                .args(["clone", "-q"])
                .arg(&inplace_git_dir)
                .arg(&clone_dir)
                .output()
                .unwrap()
                .status
                .success()
        );
        let pre_lineage = capture_escalation_git_identity(&inplace_git_dir).unwrap();
        std::fs::rename(inplace_git_dir.join(".git"), inplace_git_dir.join(".git_orig_save")).unwrap();
        std::fs::rename(clone_dir.join(".git"), inplace_git_dir.join(".git")).unwrap();
        let same_lineage_res = verify_in_place_escalation_git_identity(&inplace_git_dir, &pre_lineage);
        std::fs::rename(inplace_git_dir.join(".git"), clone_dir.join(".git")).unwrap();
        std::fs::rename(inplace_git_dir.join(".git_orig_save"), inplace_git_dir.join(".git")).unwrap();
        assert!(
            same_lineage_res.is_err(),
            "M23-02: Same-lineage `.git` replacement MUST fail closed via OS filesystem identity!"
        );
        let _ = std::fs::remove_dir_all(&clone_dir);

        // M22-02 positive control: genuinely non-Git workspace remaining non-Git still succeeds as `escalated`!
        #[cfg(windows)]
        let ok_provider = {
            let p = dir.join("mock_ok_provider.cmd");
            std::fs::write(&p, "@echo off\r\necho fixed cleanly\r\n").unwrap();
            p
        };
        #[cfg(unix)]
        let ok_provider = {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.join("mock_ok_provider.sh");
            std::fs::write(&p, "#!/bin/sh\necho 'fixed cleanly'\n").unwrap();
            let mut perms = std::fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&p, perms).unwrap();
            p
        };
        let mut ok_cfg = EquinoxConfig::default();
        ok_cfg.providers.claude_bin = ok_provider.to_string_lossy().to_string();
        let mut nongit_esc_wo = inplace_wo.clone();
        nongit_esc_wo.id = "wo_m22_nongit_ok".into();
        nongit_esc_wo.repo_path = non_git_dir.to_string_lossy().to_string();
        esc_db.insert_work_order(&nongit_esc_wo).unwrap();
        let nongit_res = rt
            .block_on(escalate_work_order(
                &esc_db,
                &ok_cfg,
                &esc2_tx,
                &nongit_esc_wo.id,
                "claude",
            ))
            .expect("Genuinely non-Git workspace remaining non-Git must still escalate cleanly");
        assert_eq!(nongit_res.status, "escalated");
        assert!(nongit_res.git_diff.is_none());

        drop(esc_db);
        let _ = std::fs::remove_dir_all(&inplace_git_dir);

        let _ = std::fs::remove_dir_all(&unborn_dir);
        let _ = std::fs::remove_dir_all(&non_git_dir);
        let _ = std::fs::remove_dir_all(&corrupt_git_dir);

        // H17-01 + L18-01 + L19-01: Deadline-bounded shell returns promptly with timeout diagnostic
        // AND strictly verifies descendant termination (zero silent skip when node fixture is active!).
        let pid_file = dir.join("descendant.pid");
        let _ = std::fs::remove_file(&pid_file);
        let use_node_fixture = crate::arena_verifier::node_available();
        let cmd = if use_node_fixture {
            "node -e \"const fs=require('fs'),cp=require('child_process');const c=cp.spawn(process.execPath,['-e','setTimeout(()=>{},20000)']);fs.writeFileSync('descendant.pid',String(c.pid));setTimeout(()=>{},20000);\""
        } else if cfg!(windows) {
            "ping -n 10 127.0.0.1"
        } else {
            "sleep 10"
        };
        let dl = Instant::now() + Duration::from_millis(1100);
        let t0 = Instant::now();
        let outcome = run_shell_in_dir_with_deadline_typed(&dir, None, cmd, dl);
        assert!(!outcome.ok, "Timed-out command must fail: {}", outcome.output);
        assert!(outcome.timed_out && outcome.infra_error, "Timeout must set timed_out + infra_error");
        assert!(
            outcome.output.contains("timed out"),
            "Timeout diagnostic must mention 'timed out', got: {}",
            outcome.output
        );
        assert!(
            t0.elapsed() < Duration::from_millis(2000),
            "Timeout + process-tree cleanup must finish within tight tolerance (took {:?})",
            t0.elapsed()
        );
        if use_node_fixture {
            let raw_pid = std::fs::read_to_string(&pid_file)
                .expect("Descendant fixture MUST create descendant.pid before deadline");
            let dpid: u32 = raw_pid
                .trim()
                .parse()
                .expect("descendant.pid MUST contain a valid numeric PID");
            std::thread::sleep(Duration::from_millis(120));
            #[cfg(windows)]
            {
                let out = Command::new("tasklist")
                    .args(["/FI", &format!("PID eq {dpid}"), "/FO", "CSV", "/NH"])
                    .output()
                    .expect("tasklist must execute cleanly on Windows");
                assert!(out.status.success(), "tasklist must exit 0");
                let txt = String::from_utf8_lossy(&out.stdout);
                assert!(
                    !txt.contains(&format!("\"{dpid}\"")),
                    "Descendant PID {dpid} must be terminated on timeout! tasklist={txt}"
                );
            }
            #[cfg(unix)]
            {
                // L20-01: Accept ONLY `ESRCH` as proof of process absence (fail on `EPERM` or alive!).
                let rc = unsafe { libc::kill(dpid as libc::pid_t, 0) };
                let err = std::io::Error::last_os_error();
                assert!(
                    rc == -1 && err.raw_os_error() == Some(libc::ESRCH),
                    "Descendant PID {dpid} must be absent with ESRCH on timeout! rc={rc}, err={err:?}"
                );
            }
        }

        // M18-01: Orphan reaper (`reap_orphaned_work_orders`) AND `fail_if_stale_orphan` MUST
        // persist explicit `WorkOrderFailureCategory::Infrastructure` so AIMD never penalizes models!
        let db_path = dir.join("c19_orphan.db");
        let db = Db::open(&db_path).unwrap();
        let old_ts = (Utc::now() - chrono::Duration::seconds(180)).to_rfc3339();
        let mut stale_wo = WorkOrder {
            id: "wo_c19_stale_orphan".into(),
            requested_by: "claude".into(),
            assigned_engine: "local".into(),
            repo_path: dir.to_string_lossy().to_string(),
            title: "Stale orphan test".into(),
            spec: "noop".into(),
            files_hint: vec![],
            verify_cmd: None,
            use_worktree: false,
            status: "running".into(),
            worktree_path: None,
            branch_name: None,
            steps_taken: 0,
            max_steps: 4,
            summary: None,
            git_diff: None,
            diff_lines_added: 0,
            diff_lines_removed: 0,
            verify_passed: None,
            verify_output: None,
            local_tokens_in: 0,
            local_tokens_out: 0,
            frontier_tokens_saved: 0,
            duration_ms: 0,
            error: None,
            created_at: old_ts.clone(),
            started_at: Some(old_ts.clone()),
            finished_at: None,
            quality_score: 0,
            local_model: "rnj-1:latest".into(),
            local_model_label: None,
            task_category: "tests".into(),
            verified_patch_sha256: None,
            failure_category: None,
            audit_report: None,
            escalate_to: None,
            tool_errors: 0,
        };
        db.insert_work_order(&stale_wo).unwrap();
        mark_daemon_owns_queue();
        assert!(fail_if_stale_orphan(&db, &mut stale_wo));
        assert_eq!(stale_wo.failure_category, Some(WorkOrderFailureCategory::Infrastructure));
        let reloaded_stale = db.get_work_order("wo_c19_stale_orphan").unwrap().unwrap();
        assert_eq!(reloaded_stale.failure_category, Some(WorkOrderFailureCategory::Infrastructure));

        // R7 (P0-1): Active Magnitude work order at 250s MUST NOT be killed by status polling,
        // and apply-eligibility MUST require a valid `verified_patch_sha256` certificate!
        let mag_ts = (Utc::now() - chrono::Duration::seconds(250)).to_rfc3339();
        let mut mag_wo = stale_wo.clone();
        mag_wo.id = "wo_r7_mag_live".into();
        mag_wo.status = "running".into();
        mag_wo.local_model = "hf:ISTA-DASLab/Qwen4-35B-A3B.gguf".into();
        mag_wo.started_at = Some(mag_ts.clone());
        mag_wo.created_at = mag_ts;
        mag_wo.finished_at = None;
        mag_wo.error = None;
        mag_wo.failure_category = None;
        db.insert_work_order(&mag_wo).unwrap();
        if let Ok(mut g) = queue_state().inner.lock() {
            g.running_ids.push(mag_wo.id.clone());
        }
        assert!(
            !fail_if_stale_orphan(&db, &mut mag_wo),
            "R7: tracked Magnitude work order at 250s must not be reaped prematurely"
        );
        if let Ok(mut g) = queue_state().inner.lock() {
            g.running_ids.retain(|id| id != &mag_wo.id);
        }
        let mag_old_ts = (Utc::now() - chrono::Duration::seconds(500)).to_rfc3339();
        mag_wo.started_at = Some(mag_old_ts);
        assert!(
            fail_if_stale_orphan(&db, &mut mag_wo),
            "R7: stale Magnitude work order past 480s must be reaped"
        );
        let mut apply_check = mag_wo.clone();
        apply_check.worktree_path = Some(dir.to_string_lossy().to_string());
        apply_check.status = "succeeded".into();
        apply_check.verify_passed = Some(true);
        apply_check.verified_patch_sha256 = None;
        assert!(!is_worktree_apply_eligible(&apply_check));
        apply_check.verified_patch_sha256 = Some("deadbeef".into());
        assert!(is_worktree_apply_eligible(&apply_check));

        let mut sql_orphan = stale_wo.clone();
        sql_orphan.id = "wo_c19_sql_orphan".into();
        sql_orphan.status = "running".into();
        sql_orphan.failure_category = None;
        sql_orphan.finished_at = None;
        sql_orphan.error = None;
        db.insert_work_order(&sql_orphan).unwrap();
        assert_eq!(db.reap_orphaned_work_orders().unwrap(), 1);
        let reaped = db.get_work_order("wo_c19_sql_orphan").unwrap().unwrap();
        assert_eq!(reaped.status, "failed");
        assert_eq!(reaped.failure_category, Some(WorkOrderFailureCategory::Infrastructure));
        drop(db);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn magnitude_cycle2_cold_load_ram_admission_and_optional_verify_self_repair_gate() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // H-03: Primary Ollama daemon online with small fast model, Coder lane set to cold 80B Magnitude MoE ->
        // `is_model_resident(&coder_cfg)` MUST return `false`, and RAM admission MUST reject insufficient RAM!
        let ollama_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ollama_addr = ollama_listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for _ in 0..4 {
                if let Ok((mut sock, _)) = ollama_listener.accept().await {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let body = if req.starts_with("GET /api/ps") {
                        r#"{"models":[{"name":"granite4:tiny-h"}]}"#
                    } else {
                        r#"{"object":"list","data":[{"id":"granite4:tiny-h"}]}"#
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

        let mut cfg = EquinoxConfig::default();
        cfg.local_engine.mode = "external".into();
        cfg.local_engine.endpoint = format!("http://{}/v1", ollama_addr);
        cfg.local_engine.model = "granite4:tiny-h".into();
        cfg.local_engine.coder_backend = Some("magnitude".into());
        cfg.local_engine.coder_endpoint = Some("http://127.0.0.1:10100/inference/v1".into());
        cfg.local_engine.coder_model = Some("qwen3-next-80b-a3b".into());

        let engine = LocalEngineManager::new_for_test(
            &cfg.local_engine,
            Some(16_384),
            Some(format!("http://{}", ollama_addr)),
        );
        // Primary Ollama is reachable and `status` would be "ready", yet coder lane is NOT resident!
        let coder_cfg = cfg.local_engine.for_coder_role();
        let resident = engine.is_model_resident(&coder_cfg).await;
        assert!(!resident, "H-03: Cold Magnitude 80B coder MUST NOT be treated as resident!");
        let admission = evaluate_cold_load_ram_admission(&cfg, resident, 4096, Some(16_384));
        assert!(
            admission.is_err(),
            "H-03: Cold 80B Magnitude load with only 4 GiB free RAM MUST fail admission!"
        );
        srv.abort();

        // M-08: Optional `run_verify` failure after edit on `verify_cmd = None` job MUST trigger Self-Repair Gate,
        // and a subsequent edit MUST invalidate the stale optional failure!
        assert!(
            verify_failure_is_fresh(1, None, None, Some(1), Some(false)),
            "M-08: Fresh optional verify failure at edit_gen=1 MUST trigger Self-Repair Gate!"
        );
        assert!(
            !verify_failure_is_fresh(2, None, None, Some(1), Some(false)),
            "M-08: Post-failure edit (edit_gen=2) MUST invalidate stale optional failure from edit_gen=1!"
        );
        assert!(
            !verify_failure_is_fresh(2, Some(1), Some(false), None, None),
            "M-08: Post-failure edit MUST also invalidate stale official failure from edit_gen=1!"
        );
        assert!(
            verify_failure_is_fresh(2, Some(2), Some(false), None, None),
            "Fresh official verify failure at edit_gen=2 MUST trigger Self-Repair Gate!"
        );
        // C2-M06: A failed optional verify followed by an unverified edit MUST NOT disappear into `None` (unverified success)!
        assert_eq!(
            resolve_final_verify_passed(None, None, true),
            Some(false),
            "C2-M06: Outstanding optional verify failure after unverified edit MUST finalize as Some(false)!"
        );
        assert_eq!(
            resolve_final_verify_passed(None, Some(true), false),
            None,
            "Fresh passing optional verify clears the failure obligation cleanly without forging Some(true)"
        );

        // C2-H02: Production worker scope derivation MUST isolate same-basename repositories (`CompanyA/Equinox` vs `CompanyB/Equinox`)!
        let dir_iso = std::env::temp_dir().join(format!("eq_c3_worker_iso_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir_iso).unwrap();
        let db_iso = Db::open(&dir_iso.join("iso.db")).unwrap();
        let scope_a = crate::config::canonical_repo_scope("D:/CompanyA/Equinox");
        let scope_b = crate::config::canonical_repo_scope("D:/CompanyB/Equinox");
        assert_ne!(scope_a, scope_b);
        let _ = db_iso.insert_memory(crate::db::NewMemory {
            kind: "project".into(),
            scope: scope_b.clone(),
            title: "REPO_B_PRIVATE_MEMORY".into(),
            content: "Secret architecture of CompanyB Equinox".into(),
            source_provider: "claude".into(),
            tags: vec![],
            pinned: false,
        });
        let _ = db_iso.insert_memory(crate::db::NewMemory {
            kind: "project".into(),
            scope: "Equinox".into(),
            title: "LEGACY_BARE_EQUINOX_MEMORY".into(),
            content: "Legacy colliding bare alias memory".into(),
            source_provider: "claude".into(),
            tags: vec![],
            pinned: false,
        });
        let digest_a = brain::build_compact_digest_for_repo(
            &db_iso,
            Some(&scope_a),
            Some("D:/CompanyA/Equinox"),
            "local",
            4000,
        )
        .unwrap();
        assert!(
            !digest_a.markdown.contains("REPO_B_PRIVATE_MEMORY")
                && !digest_a.markdown.contains("LEGACY_BARE_EQUINOX_MEMORY"),
            "C2-H02: Canonical worker scope MUST isolate CompanyA/Equinox from CompanyB and bare `Equinox` memories!\n{}",
            digest_a.markdown
        );
        drop(db_iso);
        let _ = std::fs::remove_dir_all(&dir_iso);
    }

    #[tokio::test]
    async fn f_h01_context_compressor_blocks_remote_https_primary() {
        let dir = std::env::temp_dir().join(format!("equinox_fh01_cmp_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("cmp.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.local_engine.mode = "external".into();
        cfg.local_engine.endpoint = "https://remote-gateway.example/v1".into();
        cfg.local_engine.model = "remote-model".into();
        let engine = LocalEngineManager::new_for_test(&cfg.local_engine, Some(16_384), None);

        let (tx, _rx) = broadcast::channel::<String>(8);
        let err = compress_context(
            &db,
            &cfg,
            &engine,
            &tx,
            CompressContextReq {
                caller_provider: "claude".into(),
                question: "Summarize secret code".into(),
                repo_path: None,
                paths: vec![],
                raw_text: Some("PRIVATE_REPO_SOURCE_SNIPPET_DO_NOT_EXFILTRATE".into()),
            },
        )
        .await
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.to_ascii_lowercase().contains("loopback")
                || msg.contains("--local-only")
                || msg.contains("remoto"),
            "F-H01: Context Compressor MUST block remote HTTPS primary! got: {msg}"
        );
        assert_eq!(
            engine.outbound_request_count(),
            0,
            "F-H01: Context Compressor MUST make ZERO outbound HTTP attempts to remote HTTPS primary!"
        );
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn f_h01_audit_work_order_diff_local_blocks_remote_https_primary() {
        let dir = std::env::temp_dir().join(format!("equinox_fh01_audit_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("audit.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.local_engine.mode = "external".into();
        cfg.local_engine.endpoint = "https://remote-gateway.example/v1".into();
        cfg.local_engine.model = "remote-audit-model".into();
        let engine = LocalEngineManager::new_for_test(&cfg.local_engine, Some(16_384), None);

        let mut wo = create_work_order(
            &db,
            &cfg,
            DispatchWorkOrderReq {
                title: "Clean business logic diff".into(),
                spec: "Update pricing formula".into(),
                repo_path: dir.to_string_lossy().to_string(),
                files_hint: vec!["src/pricing.rs".into()],
                verify_cmd: None,
                use_worktree: Some(false),
                requested_by: "claude".into(),
                target_engine: Some("local".into()),
                escalate_to: None,
                max_steps: Some(4),
            },
        )
        .unwrap();
        wo.status = "succeeded".into();
        wo.git_diff = Some(
            "diff --git a/src/pricing.rs b/src/pricing.rs\n--- a/src/pricing.rs\n+++ b/src/pricing.rs\n@@ -1,1 +1,1 @@\n-fn rate() -> u32 { 10 }\n+fn rate() -> u32 { 12 }\n"
                .into(),
        );
        db.update_work_order(&wo).unwrap();

        let (tx, _rx) = broadcast::channel::<String>(8);
        let err = audit_work_order_diff(&db, &cfg, &engine, &tx, &wo.id, "local")
            .await
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.to_ascii_lowercase().contains("loopback")
                || msg.contains("--local-only")
                || msg.contains("remoto"),
            "F-H01: Local work-order audit MUST fail closed against remote HTTPS primary! got: {msg}"
        );
        assert_eq!(
            engine.outbound_request_count(),
            0,
            "F-H01: Local work-order audit MUST make ZERO outbound HTTP attempts to remote HTTPS primary!"
        );
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn derives_readable_work_order_titles_and_extracts_verify_error_context() {
        assert_eq!(
            derive_work_order_title("Custom Title", &["a.ts".into()], "Create b.ts"),
            "Custom Title"
        );
        assert_eq!(
            derive_work_order_title(
                "Offloaded Task",
                &["tests/run_sim_tests.gd".into()],
                "Add edge case checks in run_sim_tests.gd"
            ),
            "Add tests/run_sim_tests.gd"
        );
        assert_eq!(
            derive_work_order_title("Offloaded Task", &[], "### Fix save resume serialization bug"),
            "Fix save resume serialization bug"
        );

        let dir = std::env::temp_dir().join(format!("equinox_r9_ctx_{}", Uuid::new_v4()));
        let tests_dir = dir.join("tests");
        std::fs::create_dir_all(&tests_dir).unwrap();
        let gd_path = tests_dir.join("run_sim_tests.gd");
        let mut lines = Vec::new();
        for i in 1..=25 {
            if i == 15 {
                lines.push("for in bad_syntax:".to_string());
            } else {
                lines.push(format!("var line_{i}: int = {i}"));
            }
        }
        std::fs::write(&gd_path, lines.join("\n")).unwrap();
        let verify_out = "SCRIPT ERROR: Parse Error: Expected loop variable name\n   at: GDScript::reload (res://tests/run_sim_tests.gd:15)\n   at: ../outside.gd:3";
        let ctx = extract_verify_error_context_snippet(
            &dir,
            Some(&dir),
            verify_out,
            &["tests/run_sim_tests.gd".into()],
        )
        .expect("should extract Godot res:// snippet");
        assert!(ctx.contains("[tests/run_sim_tests.gd:15]"));
        assert!(ctx.contains(">>> 15: for in bad_syntax:"));
        assert!(ctx.contains("    7: var line_7: int = 7"));
        assert!(ctx.contains("    23: var line_23: int = 23"));
        assert!(!ctx.contains("outside.gd"), "parent-dir traversal must be ignored!");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summarize_verify_error_line_picks_highest_signal_line() {
        let out = "Godot Engine v4.4\nLoading scene...\nERROR: Parse error at line 12: unexpected token\nDone.\n";
        assert_eq!(
            summarize_verify_error_line(Some(out)),
            "ERROR: Parse error at line 12: unexpected token"
        );
        assert_eq!(
            summarize_verify_error_line(Some("  \n  first real line\nsecond\n")),
            "first real line"
        );
        assert_eq!(
            summarize_verify_error_line(None),
            "Verification command exited non-zero."
        );
    }
}

/// Extracts the single highest-signal error line from verification output so failed Work Orders
/// always persist a readable `wo.error` reason instead of `null`.
pub(crate) fn summarize_verify_error_line(verify_output: Option<&str>) -> String {
    let Some(raw) = verify_output.map(str::trim).filter(|s| !s.is_empty()) else {
        return "Verification command exited non-zero.".to_string();
    };
    let mut first_non_empty: Option<&str> = None;
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if first_non_empty.is_none() {
            first_non_empty = Some(t);
        }
        let low = t.to_ascii_lowercase();
        if low.contains("error")
            || low.contains("failed")
            || low.contains("panic")
            || low.contains("assertion")
            || low.contains("parse error")
            || low.contains("script error")
            || t.starts_with(">>>")
            || low.starts_with("exit=")
        {
            return truncate(t, 180);
        }
    }
    truncate(first_non_empty.unwrap_or("Verification command exited non-zero."), 180)
}

/// Returns the forensic per-run JSONL trace path (`~/.equinox/logs/runs/<wo_id>.jsonl`).
pub fn run_trace_log_path(wo_id: &str) -> PathBuf {
    crate::config::EquinoxConfig::home_dir()
        .join("logs")
        .join("runs")
        .join(format!("{wo_id}.jsonl"))
}

fn append_run_trace_event(wo_id: &str, event: serde_json::Value) {
    if cfg!(test) {
        return;
    }
    let path = run_trace_log_path(wo_id);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(line) = serde_json::to_string(&event) {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(f, "{line}");
        }
    }
}

fn prune_old_run_logs(keep_max: usize) {
    if cfg!(test) {
        return;
    }
    let dir = crate::config::EquinoxConfig::home_dir().join("logs").join("runs");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
        .filter_map(|p| {
            let m = std::fs::metadata(&p).ok()?.modified().ok()?;
            Some((m, p))
        })
        .collect();
    if files.len() <= keep_max {
        return;
    }
    files.sort_by_key(|(m, _)| *m);
    let drop_n = files.len().saturating_sub(keep_max);
    for (_, p) in files.into_iter().take(drop_n) {
        let _ = std::fs::remove_file(p);
    }
}

/// Lightweight automatic syntax verification when a caller omits `verify_cmd`.
/// Returns `Some((true, msg))` when every touched file has a supported syntax checker and passes,
/// `Some((false, msg))` on the first syntax error, or `None` when any touched file lacks a standalone
/// checker (or the runtime binary is unavailable), failing open to unverified honestly.
fn run_auto_syntax_verify(
    workspace_dir: &Path,
    touched_files: &HashSet<String>,
) -> Option<(bool, String)> {
    if touched_files.is_empty() {
        return None;
    }
    let mut sorted_files: Vec<&String> = touched_files.iter().collect();
    sorted_files.sort();
    let mut checked: Vec<String> = Vec::new();
    for rel in sorted_files {
        let abs = if Path::new(rel).is_absolute() {
            PathBuf::from(rel)
        } else {
            workspace_dir.join(rel)
        };
        if !abs.is_file() {
            return None;
        }
        let ext = abs
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "json" => {
                let text = std::fs::read_to_string(&abs).ok()?;
                if let Err(e) = serde_json::from_str::<serde_json::Value>(&text) {
                    return Some((false, format!("auto_syntax_verify JSON failed ({rel}): {e}")));
                }
                checked.push(rel.clone());
            }
            "toml" => {
                let text = std::fs::read_to_string(&abs).ok()?;
                if let Err(e) = toml::from_str::<toml::Value>(&text) {
                    return Some((false, format!("auto_syntax_verify TOML failed ({rel}): {e}")));
                }
                checked.push(rel.clone());
            }
            "js" | "mjs" | "cjs" => {
                let out = run_cmd_with_timeout("node", &["--check", &abs.to_string_lossy()], 10)?;
                if !out.0 {
                    return Some((
                        false,
                        format!("auto_syntax_verify JS failed ({rel}): {}", out.1.trim()),
                    ));
                }
                checked.push(rel.clone());
            }
            "py" => {
                let abs_s = abs.to_string_lossy().to_string();
                let mut ran = None;
                if let Some(py_path) = resolve_python_executable(workspace_dir) {
                    ran = run_cmd_with_timeout(
                        &py_path.to_string_lossy(),
                        &["-m", "py_compile", &abs_s],
                        10,
                    );
                }
                if ran.is_none() {
                    for bin in ["py", "python", "python3"] {
                        if let Some(res) =
                            run_cmd_with_timeout(bin, &["-m", "py_compile", &abs_s], 10)
                        {
                            ran = Some(res);
                            break;
                        }
                    }
                }
                if ran.is_none() && crate::config::which_binary("uv").is_some() {
                    ran = run_cmd_with_timeout(
                        "uv",
                        &["run", "--no-project", "python", "-m", "py_compile", &abs_s],
                        10,
                    );
                }
                let out = ran?;
                if !out.0 {
                    return Some((
                        false,
                        format!("auto_syntax_verify Python failed ({rel}): {}", out.1.trim()),
                    ));
                }
                checked.push(rel.clone());
            }
            _ => return None,
        }
    }
    if checked.is_empty() {
        None
    } else {
        Some((
            true,
            format!("auto_syntax_verify passed: {}", checked.join(", ")),
        ))
    }
}

/// Resolves a real, runnable Python interpreter without hitting Windows Store 0-byte stubs.
/// Order: workspace virtualenv -> PATH (`py`/`python`/`python3`) -> `uv` managed Pythons -> standard user installs.
fn resolve_python_executable(workspace: &Path) -> Option<PathBuf> {
    let is_real_py = |p: &Path| -> bool {
        if !p.is_file() {
            return false;
        }
        #[cfg(windows)]
        {
            let lower = p.to_string_lossy().to_ascii_lowercase();
            if lower.contains("\\microsoft\\windowsapps\\") {
                return false;
            }
        }
        true
    };

    // 1. Workspace virtualenvs
    for rel in [
        ".venv/Scripts/python.exe",
        "venv/Scripts/python.exe",
        ".venv/bin/python3",
        ".venv/bin/python",
        "venv/bin/python3",
    ] {
        let cand = workspace.join(rel);
        if is_real_py(&cand) {
            return Some(cand);
        }
    }

    // 2. PATH binaries (ignoring Windows Store alias stubs)
    for name in ["py", "python", "python3"] {
        if let Some(cand) = crate::config::which_binary(name) {
            if is_real_py(&cand) {
                return Some(cand);
            }
        }
    }

    // 3. `uv`-managed Python installations (newest version first)
    let mut uv_roots: Vec<(PathBuf, &str)> = Vec::new();
    #[cfg(windows)]
    if let Some(data_dir) = dirs::data_dir() {
        uv_roots.push((data_dir.join("uv").join("python"), "python.exe"));
    }
    #[cfg(not(windows))]
    if let Some(local_data) = dirs::data_local_dir() {
        uv_roots.push((local_data.join("uv").join("python"), "bin/python3"));
    }
    for (root, inner) in uv_roots {
        if let Ok(entries) = std::fs::read_dir(&root) {
            let mut dirs_list: Vec<PathBuf> = entries
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            dirs_list.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
            for d in dirs_list {
                let cand = d.join(inner);
                if is_real_py(&cand) {
                    return Some(cand);
                }
            }
        }
    }

    // 4. Standard Windows user Python installs (%LOCALAPPDATA%\Programs\Python\Python3*\python.exe)
    #[cfg(windows)]
    if let Some(local_data) = dirs::data_local_dir() {
        let root = local_data.join("Programs").join("Python");
        if let Ok(entries) = std::fs::read_dir(&root) {
            let mut dirs_list: Vec<PathBuf> = entries
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            dirs_list.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
            for d in dirs_list {
                let cand = d.join("python.exe");
                if is_real_py(&cand) {
                    return Some(cand);
                }
            }
        }
    }

    None
}

fn run_cmd_with_timeout(bin: &str, args: &[&str], timeout_secs: u64) -> Option<(bool, String)> {
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => return None,
    };
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        match child.try_wait() {
            Ok(Some(_status)) => {
                let output = child.wait_with_output().ok()?;
                let ok = output.status.success();
                let mut msg = String::from_utf8_lossy(&output.stderr).to_string();
                if msg.trim().is_empty() {
                    msg = String::from_utf8_lossy(&output.stdout).to_string();
                }
                return Some((ok, msg));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return None,
        }
    }
}

#[cfg(test)]
mod auto_syntax_tests {
    use super::*;

    #[test]
    fn test_run_auto_syntax_verify_json_mjs_md() {
        let dir = std::env::temp_dir().join(format!("eq_auto_syn_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();

        let good_json = dir.join("ok.json");
        std::fs::write(&good_json, r#"{"a": 1, "b": [true, false]}"#).unwrap();
        let mut s1 = HashSet::new();
        s1.insert("ok.json".to_string());
        assert!(matches!(run_auto_syntax_verify(&dir, &s1), Some((true, _))));

        let bad_json = dir.join("bad.json");
        std::fs::write(&bad_json, r#"{"a": }"#).unwrap();
        let mut s2 = HashSet::new();
        s2.insert("bad.json".to_string());
        assert!(matches!(run_auto_syntax_verify(&dir, &s2), Some((false, _))));

        let md = dir.join("note.md");
        std::fs::write(&md, "# hello\n").unwrap();
        let mut s3 = HashSet::new();
        s3.insert("note.md".to_string());
        assert!(run_auto_syntax_verify(&dir, &s3).is_none());

        let mjs = dir.join("ok.mjs");
        std::fs::write(&mjs, "export function clamp(v, min, max) { return Math.min(max, Math.max(min, v)); }\n").unwrap();
        let mut s4 = HashSet::new();
        s4.insert("ok.mjs".to_string());
        if let Some((ok, msg)) = run_auto_syntax_verify(&dir, &s4) {
            assert!(ok, "expected valid mjs to pass: {msg}");
        }

        if resolve_python_executable(&dir).is_some() {
            let good_py = dir.join("ok.py");
            std::fs::write(&good_py, "def clamp(v, lo, hi):\n    return max(lo, min(hi, v))\n").unwrap();
            let mut s5 = HashSet::new();
            s5.insert("ok.py".to_string());
            assert!(
                matches!(run_auto_syntax_verify(&dir, &s5), Some((true, _))),
                "expected valid py to pass auto syntax verify"
            );

            let bad_py = dir.join("bad.py");
            std::fs::write(&bad_py, "def broken(:\n    pass\n").unwrap();
            let mut s6 = HashSet::new();
            s6.insert("bad.py".to_string());
            assert!(
                matches!(run_auto_syntax_verify(&dir, &s6), Some((false, _))),
                "expected broken py to fail auto syntax verify"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rank_ollama_coder_fallbacks_prefers_coding_models_and_skips_tiny_and_embeddings() {
        let models = vec![
            "nomic-embed-text:latest".to_string(),
            "qwen3-coder:480b-cloud".to_string(),
            "deepseek-v3:cloud".to_string(),
            "granite4:tiny-h".to_string(),
            "cogito:14b".to_string(),
            "qwen3.5:9b".to_string(),
            "llama3.2:3b".to_string(),
            "rnj-1:latest".to_string(),
            "qwen2.5:32b".to_string(),
            "RNJ-1:LATEST".to_string(),
        ];
        let ranked = rank_ollama_coder_fallbacks(&models);
        assert_eq!(
            ranked,
            vec![
                "rnj-1:latest".to_string(),
                "qwen3.5:9b".to_string(),
                "cogito:14b".to_string(),
                "qwen2.5:32b".to_string(),
            ]
        );
    }

    #[test]
    fn rank_ollama_coder_fallbacks_returns_empty_when_only_tiny_or_embeddings_installed() {
        let models = vec![
            "nomic-embed-text:latest".to_string(),
            "bge-m3:latest".to_string(),
            "granite4:tiny-h".to_string(),
            "qwen2.5:1.5b".to_string(),
            "llama3.2:3b".to_string(),
        ];
        assert!(rank_ollama_coder_fallbacks(&models).is_empty());
    }

    #[test]
    fn hydrate_godot_worktree_metadata_copies_class_cache_and_skips_imported() {
        let base = std::env::temp_dir().join(format!("eq_godot_wt_{}", Uuid::new_v4().simple()));
        let repo = base.join("repo");
        let wt = base.join("wt");
        std::fs::create_dir_all(repo.join(".godot").join("imported")).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(repo.join("project.godot"), "config_version=5\n").unwrap();
        std::fs::write(repo.join(".godot").join("global_script_class_cache.cfg"), "list=[{}]\n").unwrap();
        std::fs::write(repo.join(".godot").join("uid_cache.bin"), b"UIDS").unwrap();
        std::fs::write(repo.join(".godot").join("imported").join("heavy.ctex"), b"HEAVY").unwrap();

        hydrate_godot_worktree_metadata(&repo, &wt);

        assert!(wt.join(".godot").join("global_script_class_cache.cfg").is_file());
        assert!(wt.join(".godot").join("uid_cache.bin").is_file());
        assert!(!wt.join(".godot").join("imported").join("heavy.ctex").exists());
        let _ = std::fs::remove_dir_all(&base);
    }
}
