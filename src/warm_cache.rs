use crate::agora;
use crate::config::{self, EquinoxConfig};
use crate::db::Db;
use crate::economics;
use crate::insights;
use crate::kaizen;
use crate::llm::LocalEngineManager;
use crate::orchestrator;
use crate::providers;
use crate::setup::{self, InstallJobState};
use crate::worker;
use chrono::{Duration as ChronoDuration, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

struct CacheEntry {
    payload: Value,
    updated_at: Instant,
    soft_ttl: Duration,
}

struct WarmCacheStore {
    entries: HashMap<String, CacheEntry>,
    in_flight: HashSet<String>,
    /// C2-M10: Monotonic epoch bumped on every `evict_prefix`, preventing stale in-flight
    /// background refreshes from republishing pre-mutation setup/catalog/topology state!
    epoch: u64,
    last_warm_ms: u64,
    last_warm_at: Option<String>,
}

static CACHE_HITS: AtomicU64 = AtomicU64::new(0);
static CACHE_MISSES: AtomicU64 = AtomicU64::new(0);

fn store() -> &'static Mutex<WarmCacheStore> {
    static S: OnceLock<Mutex<WarmCacheStore>> = OnceLock::new();
    S.get_or_init(|| {
        Mutex::new(WarmCacheStore {
            entries: HashMap::new(),
            in_flight: HashSet::new(),
            epoch: 0,
            last_warm_ms: 0,
            last_warm_at: None,
        })
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct CacheLookup {
    pub value: Value,
    pub stale: bool,
}

pub fn get(key: &str) -> Option<CacheLookup> {
    let g = store().lock().ok()?;
    let entry = g.entries.get(key)?;
    CACHE_HITS.fetch_add(1, Ordering::Relaxed);
    Some(CacheLookup {
        value: entry.payload.clone(),
        stale: entry.updated_at.elapsed() >= entry.soft_ttl,
    })
}

/// C2-M10: Returns the current monotonic cache epoch BEFORE initiating an async refresh.
pub fn current_epoch() -> u64 {
    store().lock().map(|g| g.epoch).unwrap_or(0)
}

/// C2-M10: Publishes `payload` ONLY if no `evict_prefix` occurred since `expected_epoch` was captured!
/// Always clears `in_flight` so callers never deadlock waiting on a discarded stale refresh.
pub fn put_if_epoch(key: &str, payload: Value, soft_ttl_secs: u64, expected_epoch: u64) -> bool {
    if let Ok(mut g) = store().lock() {
        g.in_flight.remove(key);
        if g.epoch != expected_epoch {
            return false;
        }
        g.entries.insert(
            key.to_string(),
            CacheEntry {
                payload,
                updated_at: Instant::now(),
                soft_ttl: Duration::from_secs(soft_ttl_secs),
            },
        );
        return true;
    }
    false
}

pub fn put(key: &str, payload: Value, soft_ttl_secs: u64) {
    if let Ok(mut g) = store().lock() {
        g.entries.insert(
            key.to_string(),
            CacheEntry {
                payload,
                updated_at: Instant::now(),
                soft_ttl: Duration::from_secs(soft_ttl_secs),
            },
        );
        g.in_flight.remove(key);
    }
}

pub fn record_miss() {
    CACHE_MISSES.fetch_add(1, Ordering::Relaxed);
}

/// Marks a key as currently refreshing so concurrent requests never stampede the same scan.
pub fn try_begin_refresh(key: &str) -> bool {
    if let Ok(mut g) = store().lock() {
        g.in_flight.insert(key.to_string())
    } else {
        false
    }
}

pub fn end_refresh(key: &str) {
    if let Ok(mut g) = store().lock() {
        g.in_flight.remove(key);
    }
}

/// Marks matching keys stale (soft-invalidation) so UI STILL gets instant <2ms cached payload
/// while a single deduplicated background refresh updates them immediately.
pub fn mark_stale_prefix(prefix: &str) {
    if let Ok(mut g) = store().lock() {
        for (k, entry) in g.entries.iter_mut() {
            if k.starts_with(prefix) {
                entry.soft_ttl = Duration::from_secs(0);
            }
        }
    }
}

/// Hard-evicts matching keys (used right after explicit user config changes like Plan prices, Dual-Lane, or Hooks)
/// and bumps the monotonic cache epoch so in-flight refreshes cannot republish stale state (`C2-M10`)!
pub fn evict_prefix(prefix: &str) {
    if let Ok(mut g) = store().lock() {
        g.epoch = g.epoch.saturating_add(1);
        g.entries.retain(|k, _| !k.starts_with(prefix));
    }
}

/// M-08: Centralized invalidation for EVERY local-engine / Dual-Lane / model install/uninstall
/// mutation so setup, catalog, topology, adaptive, overview, and advisor caches stay coherent!
pub fn evict_local_engine_caches() {
    EquinoxConfig::invalidate_quota_caches();
    setup::bump_setup_revision_counter();
    if let Ok(mut g) = store().lock() {
        g.epoch = g.epoch.saturating_add(1);
        g.entries.retain(|k, _| {
            !(k.starts_with("models:")
                || k.starts_with("setup")
                || k.starts_with("topology")
                || k.starts_with("adaptive")
                || k.starts_with("overview")
                || k.starts_with("profile:"))
        });
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SystemPerfStats {
    pub equinox_rss_mb: f64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub hit_rate_pct: f64,
    pub warm_keys_count: usize,
    pub warm_keys: Vec<String>,
    pub last_warm_ms: u64,
    pub last_warm_at: Option<String>,
}

pub fn perf_stats() -> SystemPerfStats {
    let hw = config::detect_hardware();
    let hits = CACHE_HITS.load(Ordering::Relaxed);
    let misses = CACHE_MISSES.load(Ordering::Relaxed);
    let total = hits + misses;
    let hit_rate = if total > 0 {
        ((hits as f64 / total as f64) * 1000.0).round() / 10.0
    } else {
        100.0
    };
    let (keys, last_ms, last_at) = store()
        .lock()
        .map(|g| {
            let mut ks: Vec<String> = g.entries.keys().cloned().collect();
            ks.sort();
            (ks, g.last_warm_ms, g.last_warm_at.clone())
        })
        .unwrap_or_default();

    SystemPerfStats {
        equinox_rss_mb: hw.equinox_rss_mb,
        cache_hits: hits,
        cache_misses: misses,
        hit_rate_pct: hit_rate,
        warm_keys_count: keys.len(),
        warm_keys: keys,
        last_warm_ms: last_ms,
        last_warm_at: last_at,
    }
}

/// Builds the full `/api/overview` JSON payload cleanly so both HTTP handler and background pre-warmer share it.
pub async fn compute_overview_json(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
) -> Value {
    let hw = config::detect_hardware();
    let (eng_st, provs, queue) = tokio::join!(
        engine.status(&cfg.local_engine),
        providers::detect_providers(cfg),
        worker::queue_status(cfg, engine),
    );
    let stats = db.meridian_stats().ok();
    let recent_work_orders = db.list_work_orders(12).unwrap_or_default();
    let recent_events = db.list_events(25).unwrap_or_default();
    let tasks = db.list_tasks().unwrap_or_default();

    json!({
        "hardware": hw,
        "engine": eng_st,
        "providers": provs,
        "queue": queue,
        "stats": stats,
        "recent_work_orders": recent_work_orders,
        "recent_events": recent_events,
        "tasks": tasks,
        "server_url": cfg.base_url(),
    })
}

/// Spawns a single ultra-lean background pre-warmer loop:
/// 1) Warms all dashboard views 1.5s after daemon boot so the VERY FIRST browser click is <3ms!
/// 2) Refreshes warm snapshots quietly every 50s in the background (pausing while GPU is busy).
pub fn spawn_background_prewarmer(
    db: Db,
    cfg_lock: Arc<RwLock<EquinoxConfig>>,
    engine: LocalEngineManager,
    install_job: Arc<RwLock<InstallJobState>>,
) {
    tokio::spawn(async move {
        // Let the HTTP server bind & accept immediately before doing first warm pass
        tokio::time::sleep(Duration::from_millis(1200)).await;

        loop {
            // Skip heavy refresh if a local GPU job is actively running right now
            if worker::queue_is_empty() {
                let t0 = Instant::now();
                // M17-01 + C2-M10: Capture config snapshot, quota epoch, AND warm cache epoch atomically!
                let (cfg, quota_epoch, warm_epoch) = {
                    let g = cfg_lock.read().await;
                    (g.clone(), EquinoxConfig::quota_cache_epoch(), current_epoch())
                };

                // 1. Warm the unified 30d session_facets RAM cache ONCE on a blocking thread
                let db_f = db.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let now = Utc::now();
                    let _ = insights::collect_session_facets(
                        &db_f,
                        now - ChronoDuration::days(31),
                        now - ChronoDuration::hours(5),
                    );
                })
                .await;

                // 2. Warm Overview & Setup Status (parallel!)
                let (ov_json, snap) = tokio::join!(
                    compute_overview_json(&db, &cfg, &engine),
                    setup::get_setup_status_coherent(&cfg_lock, &engine, &install_job),
                );
                put_if_epoch("overview", ov_json, 25, warm_epoch);
                if snap.coherent && snap.status.install_job.state != "running" {
                    if let Ok(v) = serde_json::to_value(&snap.status) {
                        put_if_epoch(
                            "setup:status:v2",
                            json!({
                                "status": v,
                                "act_gen": snap.act_gen,
                                "setup_rev": snap.setup_rev,
                                "cfg_rev": snap.cfg_rev,
                                "job_rev": snap.job_rev,
                                "job_inst": snap.job_inst,
                            }),
                            25,
                            warm_epoch,
                        );
                    }
                }

                // 3. Warm Agora snapshot (blocking git/session scan off async pool)
                let db_a = db.clone();
                let cfg_a = cfg.clone();
                if let Ok(snap) =
                    tokio::task::spawn_blocking(move || agora::build_agora_snapshot(&db_a, &cfg_a))
                        .await
                {
                    if let Ok(v) = serde_json::to_value(&snap) {
                        EquinoxConfig::publish_if_quota_epoch(quota_epoch, || {
                            put("agora", v, 30);
                        });
                    }
                }

                // 3b. Warm Live Flow Topology snapshot with captured epoch (H18-04)!
                let topo = orchestrator::build_live_topology_snapshot_with_epoch(
                    &db,
                    &cfg,
                    &engine,
                    quota_epoch,
                )
                .await;
                if let Ok(v) = serde_json::to_value(&topo) {
                    EquinoxConfig::publish_if_quota_epoch(quota_epoch, || {
                        put_if_epoch("topology", v, 15, warm_epoch);
                    });
                }

                // 4. Warm Benchmarks (7d & 30d), Economics (7d & 30d), Context Diet, Kaizen — ALL instant from warm facets!
                let db_h = db.clone();
                let cfg_h = cfg.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    for days in [7u32, 30u32] {
                        let b = insights::compute_benchmark_report(&db_h, days, None);
                        if let Ok(v) = serde_json::to_value(&b) {
                            put(&format!("benchmarks:{days}:all"), v, 55);
                        }
                        let e = economics::compute_economics_report_cached_with_epoch(
                            &db_h,
                            &cfg_h,
                            days,
                            quota_epoch,
                        );
                        if let Ok(v) = serde_json::to_value(&e) {
                            EquinoxConfig::publish_if_quota_epoch(quota_epoch, || {
                                put(&format!("economics:{days}"), v, 60);
                            });
                        }
                    }
                    let diet = insights::audit_context_diet(&db_h);
                    if let Ok(v) = serde_json::to_value(&diet) {
                        put("context_diet", v, 55);
                    }
                    let kz = kaizen::compute_kaizen_dashboard(&db_h);
                    if let Ok(v) = serde_json::to_value(&kz) {
                        put("kaizen", v, 55);
                    }
                    let ad = crate::adaptive::build_adaptive_dashboard_with_epoch(
                        &db_h,
                        &cfg_h,
                        quota_epoch,
                    );
                    if let Ok(v) = serde_json::to_value(&ad) {
                        EquinoxConfig::publish_if_quota_epoch(quota_epoch, || {
                            put_if_epoch("adaptive", v, 25, warm_epoch);
                        });
                    }
                })
                .await;

                // 5. Warm Local Model Catalog (default "Para você" profile view — uses 6h HF/Aider/EvalPlus cache!)
                let cat = setup::recommend_catalog(&db, &cfg, &engine, "for_you", false).await;
                if let Ok(v) = serde_json::to_value(&cat) {
                    put_if_epoch("models:for_you", v, 120, warm_epoch);
                }
                if let Some(prof) = cat.profile.clone() {
                    let rep = crate::profile_advisor::build_profile_advisor_report(
                        prof,
                        &cat.models,
                        cat.usable_vram_gb,
                    );
                    if let Ok(v) = serde_json::to_value(&rep) {
                        put_if_epoch("profile:advisor", v, 90, warm_epoch);
                    }
                }

                let elapsed = t0.elapsed().as_millis() as u64;
                if let Ok(mut g) = store().lock() {
                    g.last_warm_ms = elapsed;
                    g.last_warm_at = Some(Utc::now().to_rfc3339());
                }
                tracing::debug!("Background warm cache pass completed in {elapsed}ms");
            }

            tokio::time::sleep(Duration::from_secs(50)).await;
        }
    });
}
