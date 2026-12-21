use crate::agora;
use crate::arena;
use crate::bootstrap;
use crate::brain;
use crate::codemap;
use crate::config::{self, EquinoxConfig, LocalEngineConfig};
use crate::db::{Db, NewMemory};
use crate::economics;
use crate::filter;
use crate::insights;
use crate::kaizen;
use crate::llm::LocalEngineManager;
use crate::mcp;
use crate::mcp_gateway;
use crate::ombro;
use crate::orchestrator;
use crate::providers;
use crate::remote;
use crate::review;
use crate::router;
use crate::scheduler::{self, CreateTaskReq};
use crate::setup::{self, InstallJobState};
use crate::telemetry::{self, CaptureHandoffReq};
use crate::telemetry_upload;
use crate::warm_cache;
use crate::wiki;
use crate::worker::{self, DispatchWorkOrderReq};
use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use futures_util::stream::Stream;
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::{Value, json};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::{RwLock, broadcast};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};

#[derive(RustEmbed)]
#[folder = "web/dist"]
struct WebAssets;

#[derive(Clone)]
pub struct AppState {
    pub db: Db,
    pub cfg: Arc<RwLock<EquinoxConfig>>,
    pub engine: LocalEngineManager,
    pub tx: broadcast::Sender<String>,
    pub install_job: Arc<RwLock<InstallJobState>>,
}

fn is_loopback_origin(origin: &HeaderValue) -> bool {
    let Ok(raw) = origin.to_str() else {
        return false;
    };
    let lower = raw.trim().to_ascii_lowercase();
    let host_part = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))
        .unwrap_or("");
    if host_part.is_empty() {
        return false;
    }
    let authority = host_part.split('/').next().unwrap_or("");
    remote::is_loopback_host(Some(authority))
}

pub fn build_router(state: AppState) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(|origin, _| is_loopback_origin(origin)))
        .allow_methods(Any)
        .allow_headers(Any);

    Router::new()
        // MCP Streamable HTTP endpoint
        .route("/mcp", post(mcp_http_handler))
        // Live SSE event stream
        .route("/api/events", get(sse_events))
        // Overview
        .route("/api/overview", get(get_overview))
        // Hub Chat (Auto-Router)
        .route("/api/chat", get(list_chat).post(send_chat).delete(clear_chat))
        // Shared Brain
        .route("/api/brain", get(list_or_search_brain).post(create_brain_memory))
        .route("/api/brain/digest", get(preview_digest))
        .route("/api/brain/consolidate", post(consolidate_brain))
        .route("/api/brain/scan-repos", post(scan_repos))
        .route("/api/brain/{id}/pin", patch(toggle_pin))
        .route("/api/brain/{id}", delete(delete_brain_memory))
        .route("/api/backup/export", get(export_backup))
        // Work Orders (Harness²) & Local Queue Guard
        .route("/api/work-orders", get(list_work_orders).post(dispatch_work_order))
        .route("/api/work-orders/diagnostics", get(get_work_orders_diagnostics))
        .route("/api/work-orders/{id}", get(get_work_order))
        .route("/api/work-orders/{id}/diff", get(get_work_order_full_diff))
        .route("/api/work-orders/{id}/apply", post(apply_work_order))
        .route("/api/work-orders/{id}/escalate", post(escalate_work_order))
        .route("/api/work-orders/{id}/audit", post(audit_work_order_diff))
        .route("/api/queue/status", get(get_queue_status))
        .route("/api/queue/config", post(update_queue_config))
        // Equinox v2.0: Real-Repo Benchmarks, Context Diet, Attention Radar, Idle Insights & SSOT Rules
        .route("/api/benchmarks", get(get_benchmarks))
        .route("/api/context-diet", get(get_context_diet))
        .route("/api/context/compress", post(compress_context_api))
        .route("/api/attention-radar", get(get_attention_radar))
        .route("/api/insights", get(get_insights_overview))
        .route("/api/insights/generate", post(generate_insights_now))
        .route("/api/insights/config", post(update_insights_config))
        .route("/api/insights/latest/html", get(get_latest_insights_html))
        .route("/api/insights/{id}/html", get(get_insights_html_by_id))
        .route("/api/rules", get(list_ssot_rules).post(create_ssot_rule))
        .route("/api/rules/sync", post(sync_ssot_rules))
        .route("/api/rules/{id}/toggle", patch(toggle_ssot_rule))
        .route("/api/rules/{id}", delete(delete_ssot_rule))
        // Equinox v3.0: RTK CLI Filter, Meta-MCP Gateway, 5h Quota ETA & Session Waterfall
        .route("/api/filter/stats", get(get_filter_stats))
        .route("/api/filter/preview", post(preview_filter_command))
        .route("/api/filter/config", post(update_filter_config))
        .route("/api/mcp-gateway", get(get_mcp_gateway))
        .route("/api/mcp-gateway/scan", post(scan_mcp_gateway))
        .route("/api/mcp-gateway/index/{id}", post(index_mcp_gateway_server))
        .route("/api/mcp-gateway/absorb", post(absorb_mcp_gateway))
        .route("/api/mcp-gateway/restore", post(restore_mcp_gateway))
        .route("/api/quota-radar", get(get_quota_radar))
        .route("/api/insights/session-waterfall", get(get_session_waterfall))
        .route("/api/insights/granular", get(get_granular_usage))
        // Equinox v3.0: Kaizen PDCA Engine, Correction Distiller, Brain Hygiene & AutoResearch
        .route("/api/kaizen", get(get_kaizen_dashboard))
        .route("/api/kaizen/experiments", post(create_kaizen_experiment))
        .route("/api/kaizen/experiments/evaluate", post(evaluate_kaizen_experiments))
        .route("/api/kaizen/experiments/{id}/revert", post(revert_kaizen_experiment))
        .route("/api/kaizen/distill-corrections", post(distill_kaizen_corrections))
        .route("/api/kaizen/brain-hygiene", post(run_brain_hygiene))
        .route("/api/kaizen/autoresearch/run", post(run_autoresearch_now))
        // Equinox v3.0: Orchestrator (File Leases, Agent Inbox & Mission DAG Board)
        .route("/api/orchestrator/overview", get(get_orchestrator_overview))
        .route("/api/orchestrator/topology", get(get_orchestrator_topology))
        .route("/api/orchestrator/leases", post(acquire_orchestrator_leases))
        .route("/api/orchestrator/leases/{id}", delete(release_orchestrator_lease))
        .route("/api/orchestrator/messages", post(send_orchestrator_message))
        .route("/api/orchestrator/messages/{id}", patch(ack_orchestrator_message))
        .route("/api/orchestrator/messages/{id}/rearm", post(rearm_orchestrator_message))
        .route("/api/orchestrator/missions", post(create_orchestrator_mission))
        .route("/api/orchestrator/missions/plan", post(plan_orchestrator_mission))
        .route("/api/orchestrator/missions/{id}/dispatch", post(dispatch_orchestrator_mission_wave))
        .route("/api/orchestrator/missions/{id}", delete(delete_orchestrator_mission))
        // Equinox v4.0 Studio: Ombro Live Watcher, Partituras, Connected .md Notes & Mobile Remote PWA
        .route("/api/ombro", get(get_ombro_snapshot))
        .route("/api/ombro/refresh", post(refresh_ombro_with_gpu))
        .route("/api/orchestrator/templates", get(list_mission_templates).post(save_mission_template))
        .route("/api/orchestrator/templates/{id}/launch", post(launch_mission_template))
        .route("/api/orchestrator/templates/{id}", delete(delete_mission_template))
        .route("/api/orchestrator/notes", get(list_project_notes).post(save_project_note))
        .route("/api/orchestrator/notes/{name}", delete(delete_project_note))
        .route("/api/orchestrator/master", get(get_master_relay_status))
        .route("/api/orchestrator/sessions/spawn", post(spawn_master_session))
        .route("/api/orchestrator/dispatch-queue", get(get_master_dispatch_queue))
        .route("/api/orchestrator/sessions/{id}/ack", post(ack_master_session))
        .route("/api/orchestrator/watchdog", post(toggle_master_watchdog))
        .route("/api/orchestrator/watchdog/patrol", post(trigger_master_watchdog_patrol))
        .route("/api/remote/status", get(get_remote_status))
        .route("/api/remote/config", post(update_remote_config))
        .route("/api/remote/rotate", post(rotate_remote_credentials))
        .route("/api/remote/pair", post(pair_remote_device))
        .route("/manifest.webmanifest", get(serve_pwa_manifest))
        // Equinox v5.0 Maestro: Project-First Agora, Modo Direto (Caveman), Context-Mode, CodeMap, Wiki/Auto-Mem & Review Cards
        .route("/api/agora", get(get_agora_snapshot))
        .route("/api/agora/summarize", post(summarize_agora_gpu))
        .route("/api/setup/terse-mode", post(set_terse_mode_api))
        .route("/api/context-mode/search", get(search_context_blob_api))
        .route("/api/codemap/build", post(build_codemap_api))
        .route("/api/codemap/search", get(search_codemap_api))
        .route("/api/wiki", get(list_wiki_api))
        .route("/api/wiki/compile", post(compile_wiki_api))
        .route("/api/wiki/auto-mem", post(run_auto_mem_api))
        .route("/api/reviews", get(list_reviews_api))
        .route("/api/reviews/generate", post(generate_review_api))
        .route("/api/reviews/council", post(generate_council_review_api))
        .route("/api/reviews/{id}/approve", post(approve_review_api))
        .route("/api/reviews/{id}/request-fix", post(request_fix_review_api))
        // Equinox Cycle 7: Zero-terminal Pre-Commit Guard status/install/uninstall/scan API
        .route("/api/guard/status", get(get_guard_status_api))
        .route("/api/guard/install", post(install_guard_api))
        .route("/api/guard/uninstall", post(uninstall_guard_api))
        .route("/api/guard/scan", post(scan_guard_api))
        // Equinox v5.1: AI Economics & ROI Ledger ($)
        .route("/api/economics", get(get_economics_report))
        .route("/api/economics/config", post(update_economics_config))
        .route("/api/adaptive", get(get_adaptive_dashboard_api))
        .route("/api/adaptive/budget", post(update_adaptive_budget_api))
        .route("/api/adaptive/profile", post(update_adaptive_profile_api))
        .route("/api/adaptive/weekly", post(update_adaptive_weekly_api))
        .route("/api/adaptive/quota/ask", post(ask_providers_quota_api))
        .route("/api/adaptive/quota/report", post(report_provider_quota_api))
        .route("/api/active-economy", get(get_active_economy_api))
        .route("/api/active-economy/config", post(update_active_economy_config_api))
        .route("/api/active-economy/trigger", post(trigger_active_economy_api))
        // Equinox v5.3–v5.4: Background Warm-Cache Telemetry & Custom Local Benchmark Arena v2
        .route("/api/system/perf", get(get_system_perf))
        .route("/api/arena", get(get_arena_overview_api))
        .route("/api/arena/tasks", post(upsert_arena_task_api))
        .route("/api/arena/tasks/{id}", put(update_arena_task_api).delete(delete_arena_task_api))
        .route("/api/arena/tasks/generate-personal", post(generate_personal_arena_suite_api))
        .route("/api/arena/tasks/profile", post(generate_profile_arena_suite_api))
        .route("/api/arena/co-design", post(co_design_arena_api))
        .route("/api/arena/run", post(start_arena_run_api))
        .route("/api/arena/runs/{id}/judge", post(judge_arena_run_api))
        .route("/api/arena/runs/{id}/vote", post(vote_arena_blind_api))
        .route("/api/arena/cancel", post(cancel_arena_run_api))
        // Per-Provider Telemetry & Cross-Provider Session Relay ("Passagem de Bastão")
        .route("/api/metrics/providers", get(get_provider_metrics))
        .route("/api/sessions/live", get(get_live_sessions))
        .route("/api/handoffs", get(list_handoffs))
        .route("/api/handoffs/preview", post(preview_handoff))
        .route("/api/handoffs/capture", post(capture_handoff))
        .route("/api/handoffs/{id}/claim", post(claim_handoff))
        .route("/api/handoffs/{id}/complete", post(complete_handoff))
        .route("/api/handoffs/{id}", get(get_handoff_by_id).delete(delete_handoff))
        // Tiered Scheduler
        .route("/api/tasks", get(list_tasks).post(create_task))
        .route("/api/tasks/import", post(import_tasks))
        .route("/api/tasks/{id}", put(update_task).delete(delete_task))
        .route("/api/tasks/{id}/toggle", patch(toggle_task))
        .route("/api/tasks/{id}/tier", patch(update_task_tier))
        .route("/api/tasks/{id}/run", post(trigger_task_run))
        .route("/api/tasks/{id}/runs", get(list_task_runs_for_task))
        // Glass-Box Opt-In Telemetry & Empirical AI Benchmark (`eqx-bench/v1` + `beta-diagnostics/v1`)
        .route("/api/telemetry/config", get(get_telemetry_config).post(update_telemetry_config))
        .route("/api/telemetry/preview", get(get_telemetry_preview))
        .route("/api/telemetry/last-sent", get(get_telemetry_last_sent))
        .route("/api/telemetry/send-now", post(send_telemetry_now))
        // Providers, Local Engine & 1-Click Setup
        .route("/api/setup/status", get(get_setup_status))
        .route("/api/setup/connect", post(connect_provider_oneclick))
        .route("/api/setup/protocols", post(toggle_protocols))
        .route("/api/setup/offload-mode", post(set_offload_mode))
        .route("/api/setup/hooks", post(toggle_hooks))
        .route("/api/setup/autostart", post(toggle_autostart))
        .route("/api/setup/shortcut", post(create_shortcut))
        .route("/api/setup/activate-ollama", post(activate_ollama_oneclick))
        .route("/api/setup/dual-lane", post(configure_dual_lane_api))
        .route("/api/setup/start-magnitude", post(start_magnitude_oneclick))
        .route("/api/setup/install-qwen4", post(install_qwen4_oneclick))
        .route("/api/setup/install-model", post(install_model_oneclick))
        .route("/api/setup/uninstall-model", post(uninstall_model_oneclick))
        .route("/api/setup/test-local", post(test_local_oneclick))
        .route("/api/models/recommend", get(recommend_models))
        .route("/api/models/hf-search", get(search_hf_models_api))
        .route("/api/models/intel/config", post(update_model_intel_config))
        // Equinox v5.5: Live User Profile & Personalized AI/Model Advisor
        .route("/api/profile/advisor", get(get_profile_advisor_api))
        .route("/api/profile", post(update_user_profile_api))
        .route("/api/providers", get(get_providers))
        .route("/api/providers/peer-ask", post(peer_ask))
        .route("/api/local-engine/start", post(start_local_engine))
        .route("/api/local-engine/unload", post(unload_local_engine))
        .route("/api/config/local-engine", put(update_local_engine_config))
        // Embedded Web UI
        .fallback(serve_embedded_ui)
        .layer(middleware::from_fn_with_state(state.clone(), remote_auth_guard))
        .layer(CompressionLayer::new())
        .layer(cors)
        // Outermost middleware so EVERY response — including CORS OPTIONS preflight — gets nosniff + no-referrer
        .layer(middleware::from_fn(security_headers_middleware))
        .with_state(state)
}

/// Applies baseline hardening headers (`nosniff`, `no-referrer`) across ALL responses (HTML, assets, API JSON, and `/mcp`).
async fn security_headers_middleware(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    headers.entry(header::X_CONTENT_TYPE_OPTIONS).or_insert(HeaderValue::from_static("nosniff"));
    headers.entry(header::REFERRER_POLICY).or_insert(HeaderValue::from_static("no-referrer"));
    res
}

/// Zero-friction ONLY for verified loopback peer sockets & loopback Origin;
/// unconditionally rejects invalid supplied Origins on BOTH `/api/*` and `/mcp` (per MCP 2025-11-25 spec),
/// and enforces Bearer token for remote LAN/Tailscale peers.
async fn remote_auth_guard(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path();
    let is_protected = path.starts_with("/api/") || path == "/mcp";
    if !is_protected || path == "/api/remote/pair" {
        return next.run(req).await;
    }

    let cfg = state.cfg.read().await.clone();

    // 1. Validate Origin header STRICTLY & UNCONDITIONALLY when supplied (MCP 2025-11-25 spec).
    // Even valid remote credentials MUST NOT authorize a request carrying a forged/untrusted browser Origin!
    if let Some(origin_hdr) = req.headers().get(header::ORIGIN) {
        let origin_allowed = is_loopback_origin(origin_hdr)
            || (cfg.remote.enabled && {
                let raw = origin_hdr.to_str().unwrap_or("").trim().to_ascii_lowercase();
                let req_host = req
                    .headers()
                    .get(header::HOST)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                !req_host.is_empty()
                    && (raw == format!("http://{req_host}") || raw == format!("https://{req_host}"))
            });
        if !origin_allowed {
            return err_json(
                StatusCode::FORBIDDEN,
                "Header Origin não autorizado para esta instância do Equinox.".into(),
            );
        }
    }

    // 2. Validate peer IP strictly from kernel socket ConnectInfo (NEVER trust spoofable Host header!).
    let peer_is_loopback = match req.extensions().get::<ConnectInfo<SocketAddr>>() {
        Some(ci) => ci.0.ip().is_loopback(),
        None => {
            #[cfg(test)]
            {
                let host_hdr = req.headers().get(header::HOST).and_then(|v| v.to_str().ok());
                !cfg.remote.enabled && remote::is_loopback_host(host_hdr)
            }
            #[cfg(not(test))]
            {
                false
            }
        }
    };

    if peer_is_loopback {
        return next.run(req).await;
    }

    if !cfg.remote.enabled {
        return err_json(
            StatusCode::FORBIDDEN,
            "Acesso remoto desativado no Equinox desktop.".into(),
        );
    }
    let auth_ok = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(|t| !cfg.remote.token.is_empty() && t == cfg.remote.token)
        .unwrap_or(false)
        || req
            .uri()
            .query()
            .map(|q| {
                q.split('&').any(|pair| {
                    pair.strip_prefix("token=")
                        .map(|t| !cfg.remote.token.is_empty() && t == cfg.remote.token)
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false);
    if auth_ok {
        next.run(req).await
    } else {
        err_json(StatusCode::UNAUTHORIZED, "Pareamento remoto ou Bearer token necessário.".into())
    }
}

async fn mcp_http_handler(State(state): State<AppState>, Json(req): Json<Value>) -> Response {
    match mcp::handle_rpc(req, &state.db, &state.cfg, &state.engine, &state.tx).await {
        Some(resp) => (StatusCode::OK, Json(resp)).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn sse_events(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = state.tx.subscribe();
    let stream = BroadcastStream::new(rx).filter_map(|msg| match msg {
        Ok(payload) => Some(Ok(Event::default().data(payload))),
        Err(_) => None,
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

async fn list_chat(State(state): State<AppState>) -> impl IntoResponse {
    match state.db.list_chat_messages(40) {
        Ok(messages) => (StatusCode::OK, Json(json!({"messages": messages}))).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct ChatSendBody {
    mode: Option<String>,
    prompt: String,
    scope: Option<String>,
}

async fn send_chat(
    State(state): State<AppState>,
    Json(body): Json<ChatSendBody>,
) -> impl IntoResponse {
    // P0-02: Capture config snapshot and quota cache epoch together under the same read lock!
    let (cfg, quota_epoch) = {
        let g = state.cfg.read().await;
        (g.clone(), EquinoxConfig::quota_cache_epoch())
    };
    let mode = body.mode.as_deref().unwrap_or("auto");
    match router::hub_chat_with_epoch(
        &state.db,
        &cfg,
        quota_epoch,
        &state.engine,
        &state.tx,
        mode,
        &body.prompt,
        body.scope.as_deref(),
    )
    .await
    {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn clear_chat(State(state): State<AppState>) -> impl IntoResponse {
    match state.db.clear_chat_messages() {
        Ok(_) => (StatusCode::OK, Json(json!({"ok": true}))).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn consolidate_brain(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    match router::consolidate_brain_locally(&state.db, &cfg, &state.engine, &state.tx).await {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct ScanReposBody {
    root_path: String,
}

async fn scan_repos(
    State(state): State<AppState>,
    Json(body): Json<ScanReposBody>,
) -> impl IntoResponse {
    match router::scan_git_projects(&state.db, &body.root_path, &state.tx) {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

fn deserialize_opt_opt<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<String>::deserialize(deserializer)?))
}

#[derive(Deserialize)]
struct UpdateTaskBody {
    name: String,
    schedule: String,
    notify_policy: String,
    tier: String,
    provider: String,
    #[serde(default, deserialize_with = "deserialize_opt_opt")]
    escalate_provider: Option<Option<String>>,
    command: Option<String>,
    prompt: Option<String>,
    repo_path: Option<String>,
}

async fn update_task(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<UpdateTaskBody>,
) -> impl IntoResponse {
    // R2-P2-09: Pass Option<Option<&str>> directly to atomic SQL UPDATE (None = preserve DB value;
    // Some(None) = clear to NULL; Some(Some(v)) = update).
    let escalate_owned: Option<Option<String>> = body.escalate_provider.map(|opt| {
        opt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    });
    let escalate_arg: Option<Option<&str>> = escalate_owned
        .as_ref()
        .map(|opt| opt.as_deref());
    let cmd_clean = body
        .command
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let prompt_clean = body
        .prompt
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let repo_clean = body
        .repo_path
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    match state.db.update_task_details(
        &id,
        &body.name,
        &body.schedule,
        &body.notify_policy,
        &body.tier,
        &body.provider,
        escalate_arg,
        cmd_clean.as_deref(),
        prompt_clean.as_deref(),
        repo_clean.as_deref(),
    ) {
        Ok(true) => (StatusCode::OK, Json(json!({"ok": true}))).into_response(),
        Ok(false) => err_json(StatusCode::NOT_FOUND, "Task not found".into()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct ToggleBoolBody {
    enabled: bool,
}

async fn toggle_protocols(
    State(state): State<AppState>,
    Json(body): Json<ToggleBoolBody>,
) -> impl IntoResponse {
    let mode = state.cfg.read().await.routing.offload_mode.clone();
    match setup::set_provider_protocols(body.enabled, &mode, &state.db, &state.tx) {
        Ok(message) => (StatusCode::OK, Json(json!({"ok": true, "message": message}))).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct OffloadModeBody {
    mode: String,
}

async fn set_offload_mode(
    State(state): State<AppState>,
    Json(body): Json<OffloadModeBody>,
) -> impl IntoResponse {
    match setup::set_offload_mode(&body.mode, &state.cfg, &state.db, &state.tx).await {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn toggle_hooks(
    State(state): State<AppState>,
    Json(body): Json<ToggleBoolBody>,
) -> impl IntoResponse {
    match setup::set_hooks_enforcement(body.enabled, &state.cfg, &state.db, &state.tx).await {
        Ok(val) => {
            warm_cache::evict_prefix("setup:");
            (StatusCode::OK, Json(val)).into_response()
        }
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn toggle_autostart(Json(body): Json<ToggleBoolBody>) -> impl IntoResponse {
    match setup::set_autostart(body.enabled) {
        Ok(message) => (StatusCode::OK, Json(json!({"ok": true, "message": message}))).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn create_shortcut() -> impl IntoResponse {
    match setup::install_app_shortcut() {
        Ok(message) => (StatusCode::OK, Json(json!({"ok": true, "message": message}))).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn export_backup(State(state): State<AppState>) -> impl IntoResponse {
    let memories = state.db.list_memories(None, None, 500).unwrap_or_default();
    let tasks = state.db.list_tasks().unwrap_or_default();
    let work_orders = state.db.list_work_orders(100).unwrap_or_default();
    let payload = json!({
        "exported_at": chrono::Utc::now().to_rfc3339(),
        "version": env!("CARGO_PKG_VERSION"),
        "memories": memories,
        "scheduled_tasks": tasks,
        "work_orders": work_orders,
    });
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json; charset=utf-8"),
            (header::CONTENT_DISPOSITION, "attachment; filename=\"equinox-backup.json\""),
        ],
        serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".into()),
    )
}

async fn get_overview(State(state): State<AppState>) -> impl IntoResponse {
    if let Some(hit) = warm_cache::get("overview") {
        if hit.stale && warm_cache::try_begin_refresh("overview") {
            let st = state.clone();
            tokio::spawn(async move {
                let (cfg, start_epoch) = {
                    let g = st.cfg.read().await;
                    (g.clone(), warm_cache::current_epoch())
                };
                let v = warm_cache::compute_overview_json(&st.db, &cfg, &st.engine).await;
                warm_cache::put_if_epoch("overview", v, 25, start_epoch);
            });
        }
        return Json(hit.value);
    }
    warm_cache::record_miss();
    let (cfg, start_epoch) = {
        let g = state.cfg.read().await;
        (g.clone(), warm_cache::current_epoch())
    };
    let v = warm_cache::compute_overview_json(&state.db, &cfg, &state.engine).await;
    warm_cache::put_if_epoch("overview", v.clone(), 25, start_epoch);
    Json(v)
}

#[derive(Deserialize)]
struct MetricsQuery {
    days: Option<u32>,
}

async fn get_provider_metrics(
    State(state): State<AppState>,
    Query(q): Query<MetricsQuery>,
) -> impl IntoResponse {
    let db = state.db.clone();
    let days = q.days.unwrap_or(1);
    match tokio::task::spawn_blocking(move || telemetry::compute_provider_metrics(&db, days)).await {
        Ok(report) => (StatusCode::OK, Json(report)).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn get_live_sessions() -> impl IntoResponse {
    match tokio::task::spawn_blocking(|| telemetry::discover_live_sessions(12)).await {
        Ok(sessions) => (StatusCode::OK, Json(json!({"sessions": sessions}))).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct HandoffsQuery {
    project: Option<String>,
    status: Option<String>,
}

async fn list_handoffs(
    State(state): State<AppState>,
    Query(q): Query<HandoffsQuery>,
) -> impl IntoResponse {
    match state
        .db
        .list_session_handoffs(q.project.as_deref(), q.status.as_deref(), 50)
    {
        Ok(items) => (StatusCode::OK, Json(json!({"items": items}))).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// R2-P1-02: Strictly read-only handoff fetch returning full untruncated `resume_prompt`
/// without mutating ownership (`claimed_by` / `status`).
async fn get_handoff_by_id(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.db.get_session_handoff(&id) {
        Ok(Some(h)) => (StatusCode::OK, Json(h)).into_response(),
        Ok(None) => err_json(StatusCode::NOT_FOUND, "Handoff not found".into()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// R2-P1-04 + R3-P2-02: Dry-run preview sharing the EXACT same backend prompt builder as
/// `capture_handoff` (zero DB writes, zero WIP commits) plus full uncapped `dirty_files_count`.
async fn preview_handoff(
    Json(req): Json<CaptureHandoffReq>,
) -> impl IntoResponse {
    match tokio::task::spawn_blocking(move || telemetry::preview_session_handoff_with_counts(req)).await {
        Ok(Ok((draft, dirty_files_count))) => {
            let mut val = serde_json::to_value(draft).unwrap_or_else(|_| json!({}));
            if let Some(obj) = val.as_object_mut() {
                obj.insert("dirty_files_count".into(), json!(dirty_files_count));
            }
            (StatusCode::OK, Json(val)).into_response()
        }
        Ok(Err(e)) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn capture_handoff(
    State(state): State<AppState>,
    Json(req): Json<CaptureHandoffReq>,
) -> impl IntoResponse {
    let db = state.db.clone();
    let tx = state.tx.clone();
    match tokio::task::spawn_blocking(move || telemetry::capture_session_handoff(&db, &tx, req))
        .await
    {
        Ok(Ok(saved)) => (StatusCode::CREATED, Json(saved)).into_response(),
        Ok(Err(e)) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct ClaimHandoffBody {
    claimed_by: Option<String>,
}

async fn claim_handoff(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<ClaimHandoffBody>,
) -> impl IntoResponse {
    let who = body.claimed_by.unwrap_or_else(|| "dashboard".into());
    match telemetry::resume_handoff_markdown(&state.db, &state.tx, Some(&id), None, &who) {
        Ok((h, md)) => (StatusCode::OK, Json(json!({"handoff": h, "markdown": md}))).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn complete_handoff(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.db.complete_session_handoff(&id) {
        Ok(true) => {
            let _ = state.tx.send(
                json!({"type": "handoff_updated", "data": {"id": id, "status": "completed"}})
                    .to_string(),
            );
            (StatusCode::OK, Json(json!({"ok": true}))).into_response()
        }
        Ok(false) => err_json(StatusCode::NOT_FOUND, "Handoff not found".into()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn delete_handoff(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.db.delete_session_handoff(&id) {
        Ok(true) => (StatusCode::OK, Json(json!({"ok": true}))).into_response(),
        Ok(false) => err_json(StatusCode::NOT_FOUND, "Handoff not found".into()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn get_queue_status(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    let st = worker::queue_status(&cfg, &state.engine).await;
    Json(st)
}

#[derive(Deserialize)]
struct QueueConfigBody {
    max_concurrent_local_jobs: Option<usize>,
    min_free_ram_mb: Option<u64>,
}

async fn update_queue_config(
    State(state): State<AppState>,
    Json(body): Json<QueueConfigBody>,
) -> impl IntoResponse {
    let updated_min_ram = {
        let mut cfg = state.cfg.write().await;
        match cfg.mutate_locked(|c| {
            if let Some(mc) = body.max_concurrent_local_jobs {
                c.routing.max_concurrent_local_jobs = mc.clamp(1, 3);
            }
            if let Some(mr) = body.min_free_ram_mb {
                c.routing.min_free_ram_mb = mr.clamp(1024, 16384);
            }
            Ok(c.routing.min_free_ram_mb)
        }) {
            Ok(mr) => {
                // H-05 + H4: Sync live manager RAM reserve & advance policy epoch INSIDE the config
                // write lock so every subsequent reader or queued startup sees the authoritative reserve!
                state.engine.set_min_free_ram_mb(mr);
                mr
            }
            Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    };
    let _ = updated_min_ram;
    worker::notify_queue_changed();
    let cfg = state.cfg.read().await.clone();
    let st = worker::queue_status(&cfg, &state.engine).await;
    let _ = state.tx.send(json!({"type": "queue_updated", "data": st}).to_string());
    (StatusCode::OK, Json(json!({"ok": true, "queue": st}))).into_response()
}

#[derive(Deserialize)]
struct BrainQuery {
    q: Option<String>,
    scope: Option<String>,
    repo_key: Option<String>,
    kind: Option<String>,
    pinned: Option<bool>,
    limit: Option<usize>,
    offset: Option<usize>,
}

async fn list_or_search_brain(
    State(state): State<AppState>,
    Query(q): Query<BrainQuery>,
) -> impl IntoResponse {
    let limit = q.limit.unwrap_or(60).clamp(1, 200);
    let offset = q.offset.unwrap_or(0);
    let pinned_only = q.pinned.unwrap_or(false);
    let kind_filter = q.kind.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let res = match q.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(query) => state.db.search_memories_paged_scoped(
            query,
            q.scope.as_deref(),
            q.repo_key.as_deref(),
            kind_filter,
            pinned_only,
            limit,
            offset,
        ),
        None => state.db.list_memories_paged_scoped(
            q.scope.as_deref(),
            q.repo_key.as_deref(),
            kind_filter,
            pinned_only,
            limit,
            offset,
        ),
    };
    let total_all = state.db.memory_count().unwrap_or(0);
    match res {
        Ok((items, total_matching)) => {
            let has_more = (offset + items.len()) < (total_matching.max(0) as usize);
            (
                StatusCode::OK,
                Json(json!({
                    "items": items,
                    "total_all": total_all,
                    "total_matching": total_matching,
                    "offset": offset,
                    "limit": limit,
                    "has_more": has_more,
                })),
            )
                .into_response()
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct CreateMemoryBody {
    #[serde(flatten)]
    memory: NewMemory,
    #[serde(default)]
    repo_key: Option<String>,
}

async fn create_brain_memory(
    State(state): State<AppState>,
    Json(body): Json<CreateMemoryBody>,
) -> impl IntoResponse {
    match state
        .db
        .insert_memory_with_repo_key(body.memory, body.repo_key.as_deref())
    {
        Ok(item) => {
            let _ = state.db.log_event(
                "memory",
                &item.source_provider,
                &format!("Saved memory: {}", item.title),
                &item.scope,
                0,
                0,
            );
            let _ = state
                .tx
                .send(json!({"type": "memory_updated", "data": {"id": item.id}}).to_string());
            (StatusCode::CREATED, Json(json!(item))).into_response()
        }
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct PinBody {
    pinned: bool,
}

async fn toggle_pin(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<PinBody>,
) -> impl IntoResponse {
    match state.db.toggle_memory_pin(&id, body.pinned) {
        Ok(true) => (StatusCode::OK, Json(json!({"ok": true}))).into_response(),
        Ok(false) => err_json(StatusCode::NOT_FOUND, "Memory not found".into()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn delete_brain_memory(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.db.delete_memory(&id) {
        Ok(true) => (StatusCode::OK, Json(json!({"ok": true}))).into_response(),
        Ok(false) => err_json(StatusCode::NOT_FOUND, "Memory not found".into()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct DigestQuery {
    scope: Option<String>,
    caller: Option<String>,
}

async fn preview_digest(
    State(state): State<AppState>,
    Query(q): Query<DigestQuery>,
) -> impl IntoResponse {
    let caller = q.caller.as_deref().unwrap_or("claude");
    match brain::build_compact_digest(&state.db, q.scope.as_deref(), caller, 4000) {
        Ok(d) => (StatusCode::OK, Json(d)).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Debug, Deserialize)]
struct WorkOrdersPageQuery {
    limit: Option<usize>,
    offset: Option<usize>,
}

async fn list_work_orders(
    State(state): State<AppState>,
    Query(q): Query<WorkOrdersPageQuery>,
) -> impl IntoResponse {
    // L12-05 / L13-03: Consistent single-lock server-side offset pagination with `id DESC` tie-breaker.
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let offset = q.offset.unwrap_or(0);
    match state.db.list_work_orders_paged_with_total(limit, offset) {
        Ok((mut items, total)) => {
            for wo in &mut items {
                wo.local_model_label = crate::config::resolve_magnitude_model_label(&wo.local_model);
            }
            let has_more = offset.saturating_add(items.len()) < total;
            (
                StatusCode::OK,
                Json(json!({
                    "items": items,
                    "total": total,
                    "limit": limit,
                    "offset": offset,
                    "has_more": has_more,
                })),
            )
                .into_response()
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// M12-08: Full read-only untruncated diff bound to verified worktree hash when live.
async fn get_work_order_full_diff(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match worker::read_full_work_order_diff(&state.db, &id) {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err(e) => err_json(StatusCode::NOT_FOUND, e.to_string()),
    }
}

async fn get_work_order(State(state): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match state.db.get_work_order(&id) {
        Ok(Some(mut wo)) => {
            worker::fail_if_stale_orphan(&state.db, &mut wo);
            wo.local_model_label = crate::config::resolve_magnitude_model_label(&wo.local_model);
            let steps = state.db.list_work_order_steps(&id).unwrap_or_default();
            let diagnostics = compute_work_order_diagnostics(&wo, &steps);
            (
                StatusCode::OK,
                Json(json!({
                    "work_order": wo,
                    "steps": steps,
                    "diagnostics": diagnostics
                })),
            )
                .into_response()
        }
        Ok(None) => err_json(StatusCode::NOT_FOUND, "Work order not found".into()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Debug, Deserialize)]
struct DiagnosticsQuery {
    limit: Option<usize>,
}

fn classify_failure_bucket(wo: &crate::db::WorkOrder) -> Option<(&'static str, &'static str, &'static str)> {
    if wo.status != "failed" {
        return None;
    }
    let err = wo.error.as_deref().unwrap_or("").to_lowercase();
    let sum = wo.summary.as_deref().unwrap_or("").to_lowercase();
    let vpass = wo.verify_passed;
    let bucket = if err.contains("failed calling local llm")
        || err.contains("http timeout")
        || err.contains("conexão recusada")
        || err.contains("http 409")
        || err.contains("http 5")
    {
        ("llm_http_error", "Erro HTTP LLM", "LLM HTTP error")
    } else if err.contains("sla local")
        || err.contains("tempo limite")
        || err.contains("timed out")
        || err.contains("timeout")
    {
        ("sla_timeout", "Timeout SLA", "SLA timeout")
    } else if err.contains("wddm") || err.contains("vram guard") {
        ("wddm_vram_guard", "Bloqueio VRAM (WDDM)", "WDDM VRAM guard")
    } else if err.contains("daemon foi reiniciado") {
        ("daemon_restart", "Daemon reiniciado", "Daemon restart")
    } else if err.contains("completeness gate")
        || err.contains("arquivos obrigatórios")
        || err.contains("required file")
    {
        ("completeness_gate", "Arquivos faltando", "Missing files")
    } else if err.contains("sem alterar nenhum arquivo")
        || err.contains("git_diff vazio")
        || err.contains("no file edits")
    {
        ("no_edits", "Sem edições", "No edits")
    } else if vpass == Some(false)
        || err.contains("verification failed")
        || sum.contains("verification failed")
    {
        ("verify_failed", "Verificação falhou", "Verify failed")
    } else {
        ("other", "Outros", "Other")
    };
    Some(bucket)
}

fn compute_work_order_diagnostics(
    wo: &crate::db::WorkOrder,
    steps: &[crate::db::WorkOrderStep],
) -> serde_json::Value {
    let mut llm_ms: i64 = 0;
    let mut tool_ms: i64 = 0;
    let mut verify_ms: i64 = 0;
    let mut guard_ms: i64 = 0;
    let mut harness_ms: i64 = 0;
    let mut llm_turns: usize = 0;
    let mut tool_calls: usize = 0;
    let mut guard_events: usize = 0;
    let mut verify_runs: usize = 0;

    for s in steps {
        let d = s.duration_ms.max(0);
        let tname = s.tool_name.as_deref().unwrap_or("");
        match s.actor.as_str() {
            "local_llm" => {
                llm_ms += d;
                llm_turns += 1;
            }
            "verifier" => {
                verify_ms += d;
                verify_runs += 1;
            }
            "guard" => {
                guard_ms += d;
                guard_events += 1;
            }
            "harness" => {
                harness_ms += d;
            }
            "tool" => {
                if tname == "run_verify" {
                    verify_ms += d;
                    verify_runs += 1;
                } else {
                    tool_ms += d;
                }
                tool_calls += 1;
            }
            _ => {
                tool_ms += d;
            }
        }
    }

    let accounted_ms = llm_ms + tool_ms + verify_ms + guard_ms + harness_ms;
    let total_ms = wo.duration_ms.max(0);
    let unaccounted_ms = (total_ms - accounted_ms).max(0);
    let avg_tok_per_sec = if llm_ms > 0 && wo.local_tokens_out > 0 {
        Some((((wo.local_tokens_out as f64) / (llm_ms as f64 / 1000.0)) * 10.0).round() / 10.0)
    } else {
        None
    };
    let failure_bucket = classify_failure_bucket(wo).map(|(k, _, _)| k);
    let log_candidate = worker::run_trace_log_path(&wo.id);
    let log_path = if log_candidate.is_file() {
        Some(log_candidate.to_string_lossy().to_string())
    } else {
        None
    };

    json!({
        "phase_breakdown_ms": {
            "llm_ms": llm_ms,
            "tool_ms": tool_ms,
            "verify_ms": verify_ms,
            "guard_ms": guard_ms,
            "harness_ms": harness_ms,
            "accounted_ms": accounted_ms,
            "unaccounted_ms": unaccounted_ms,
            "total_ms": total_ms,
        },
        "llm_turns": llm_turns,
        "tool_calls": tool_calls,
        "guard_events": guard_events,
        "verify_runs": verify_runs,
        "avg_tok_per_sec": avg_tok_per_sec,
        "failure_bucket": failure_bucket,
        "log_path": log_path,
    })
}

async fn get_work_orders_diagnostics(
    State(state): State<AppState>,
    Query(q): Query<DiagnosticsQuery>,
) -> impl IntoResponse {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let items = match state.db.list_work_orders(limit) {
        Ok(list) => list,
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let total = items.len();
    let mut succeeded = 0usize;
    let mut applied = 0usize;
    let mut failed = 0usize;

    let mut buckets: std::collections::BTreeMap<
        &'static str,
        (&'static str, &'static str, usize, Vec<String>),
    > = std::collections::BTreeMap::new();
    let mut models: std::collections::BTreeMap<String, (usize, usize, usize, usize, i64, i64)> =
        std::collections::BTreeMap::new();

    for wo in &items {
        let model_label = crate::config::resolve_magnitude_model_label(&wo.local_model)
            .unwrap_or_else(|| {
                if wo.local_model.trim().is_empty() {
                    "unknown".to_string()
                } else {
                    wo.local_model.clone()
                }
            });
        let entry = models.entry(model_label).or_insert((0, 0, 0, 0, 0, 0));
        entry.0 += 1;

        match wo.status.as_str() {
            "succeeded" => {
                succeeded += 1;
                entry.1 += 1;
                entry.3 += 1;
                entry.4 += wo.duration_ms.max(0);
                entry.5 += wo.local_tokens_out.max(0);
            }
            "applied" => {
                applied += 1;
                entry.1 += 1;
                entry.3 += 1;
                entry.4 += wo.duration_ms.max(0);
                entry.5 += wo.local_tokens_out.max(0);
            }
            "failed" => {
                failed += 1;
                entry.2 += 1;
                entry.3 += 1;
                entry.4 += wo.duration_ms.max(0);
                entry.5 += wo.local_tokens_out.max(0);
                if let Some((key, lpt, len)) = classify_failure_bucket(wo) {
                    let b = buckets.entry(key).or_insert((lpt, len, 0, Vec::new()));
                    b.2 += 1;
                    if b.3.len() < 3 {
                        b.3.push(wo.id.clone());
                    }
                }
            }
            _ => {}
        }
    }

    let mut failure_buckets: Vec<serde_json::Value> = buckets
        .into_iter()
        .map(|(key, (lpt, len, count, sample_ids))| {
            let pct = if failed > 0 {
                ((count as f64 / failed as f64) * 1000.0).round() / 10.0
            } else {
                0.0
            };
            json!({
                "bucket": key,
                "label_pt": lpt,
                "label_en": len,
                "count": count,
                "pct": pct,
                "sample_ids": sample_ids,
            })
        })
        .collect();
    failure_buckets.sort_by(|a, b| {
        b["count"]
            .as_u64()
            .unwrap_or(0)
            .cmp(&a["count"].as_u64().unwrap_or(0))
    });

    let mut by_model: Vec<serde_json::Value> = models
        .into_iter()
        .map(|(label, (t, ok_n, fail_n, done_n, dur_sum, tok_sum))| {
            json!({
                "model_label": label,
                "total": t,
                "succeeded": ok_n,
                "failed": fail_n,
                "avg_duration_ms": if done_n > 0 { dur_sum / (done_n as i64) } else { 0 },
                "avg_tokens_out": if done_n > 0 { tok_sum / (done_n as i64) } else { 0 },
            })
        })
        .collect();
    by_model.sort_by(|a, b| {
        b["total"]
            .as_u64()
            .unwrap_or(0)
            .cmp(&a["total"].as_u64().unwrap_or(0))
    });

    let finished = succeeded + applied + failed;
    let success_rate_pct = if finished > 0 {
        (((succeeded + applied) as f64 / finished as f64) * 1000.0).round() / 10.0
    } else {
        0.0
    };

    (
        StatusCode::OK,
        Json(json!({
            "total": total,
            "succeeded": succeeded,
            "applied": applied,
            "failed": failed,
            "success_rate_pct": success_rate_pct,
            "failure_buckets": failure_buckets,
            "by_model": by_model,
        })),
    )
        .into_response()
}

async fn dispatch_work_order(
    State(state): State<AppState>,
    Json(req): Json<DispatchWorkOrderReq>,
) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    match worker::create_work_order(&state.db, &cfg, req) {
        Ok(wo) => {
            let db_c = state.db.clone();
            let eng_c = state.engine.clone();
            let tx_c = state.tx.clone();
            let id_c = wo.id.clone();
            tokio::spawn(async move {
                let _ = worker::execute_work_order(db_c, cfg, eng_c, tx_c, id_c).await;
            });
            (StatusCode::ACCEPTED, Json(wo)).into_response()
        }
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn apply_work_order(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match worker::apply_worktree_to_repo(&state.db, &id) {
        Ok(wo) => {
            let _ = state
                .tx
                .send(json!({"type": "work_order_updated", "data": {"id": wo.id, "status": wo.status}}).to_string());
            (StatusCode::OK, Json(wo)).into_response()
        }
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct EscalateBody {
    provider: Option<String>,
}

async fn escalate_work_order(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<EscalateBody>,
) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    let target = body
        .provider
        .unwrap_or_else(|| cfg.routing.default_escalate_provider.clone());
    match worker::escalate_work_order(&state.db, &cfg, &state.tx, &id, &target).await {
        Ok(wo) => (StatusCode::OK, Json(wo)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn list_tasks(State(state): State<AppState>) -> impl IntoResponse {
    let tasks = state.db.list_tasks().unwrap_or_default();
    let runs = state
        .db
        .list_task_runs_for_overview(100)
        .unwrap_or_default();
    Json(json!({"tasks": tasks, "runs": runs}))
}

#[derive(Deserialize, Default)]
struct TaskRunsQuery {
    limit: Option<usize>,
}

async fn list_task_runs_for_task(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<TaskRunsQuery>,
) -> impl IntoResponse {
    let limit = q.limit.unwrap_or(20).clamp(1, 100);
    match state.db.list_task_runs(Some(&id), limit) {
        Ok(runs) => (StatusCode::OK, Json(json!({"runs": runs}))).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn create_task(
    State(state): State<AppState>,
    Json(req): Json<CreateTaskReq>,
) -> impl IntoResponse {
    match scheduler::create_task(&state.db, req) {
        Ok(task) => (StatusCode::CREATED, Json(task)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn import_tasks(State(state): State<AppState>) -> impl IntoResponse {
    match scheduler::import_external_tasks(&state.db) {
        Ok(summary) => (StatusCode::OK, Json(summary)).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct ToggleTaskBody {
    enabled: bool,
}

async fn toggle_task(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<ToggleTaskBody>,
) -> impl IntoResponse {
    match state.db.set_task_enabled(&id, body.enabled) {
        Ok(true) => (StatusCode::OK, Json(json!({"ok": true}))).into_response(),
        Ok(false) => err_json(StatusCode::NOT_FOUND, "Task not found".into()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct UpdateTierBody {
    tier: String,
    provider: String,
    escalate_provider: Option<String>,
}

async fn update_task_tier(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<UpdateTierBody>,
) -> impl IntoResponse {
    match state.db.update_task_tier(
        &id,
        &body.tier,
        &body.provider,
        body.escalate_provider.as_deref(),
    ) {
        Ok(true) => (StatusCode::OK, Json(json!({"ok": true}))).into_response(),
        Ok(false) => err_json(StatusCode::NOT_FOUND, "Task not found".into()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn delete_task(State(state): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match state.db.delete_task(&id) {
        Ok(true) => (StatusCode::OK, Json(json!({"ok": true}))).into_response(),
        Ok(false) => err_json(StatusCode::NOT_FOUND, "Task not found".into()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn trigger_task_run(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    match scheduler::run_task(
        state.db.clone(),
        cfg,
        state.engine.clone(),
        state.tx.clone(),
        id,
        true,
    )
    .await
    {
        Ok(run) => (StatusCode::OK, Json(run)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn get_telemetry_config(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = {
        let needs_id = state.cfg.read().await.telemetry.install_id.trim().is_empty();
        if needs_id {
            let mut g = state.cfg.write().await;
            if g.telemetry.install_id.trim().is_empty() {
                g.telemetry.ensure_install_id();
                let _ = g.save();
            }
            g.clone()
        } else {
            state.cfg.read().await.clone()
        }
    };
    let db = state.db.clone();
    let view = tokio::task::spawn_blocking(move || telemetry_upload::build_config_view(&db, &cfg))
        .await
        .unwrap_or_else(|_| telemetry_upload::build_config_view(&state.db, &EquinoxConfig::default()));
    (StatusCode::OK, Json(view)).into_response()
}

async fn update_telemetry_config(
    State(state): State<AppState>,
    Json(req): Json<telemetry_upload::UpdateTelemetryConfigReq>,
) -> impl IntoResponse {
    let updated_cfg = {
        let mut g = state.cfg.write().await;
        if let Some(level) = req.level.as_deref() {
            let norm = match level.trim().to_ascii_lowercase().as_str() {
                "off" => "off",
                "benchmark" => "benchmark",
                "beta_diagnostics" | "beta" => "beta_diagnostics",
                other => {
                    return err_json(
                        StatusCode::BAD_REQUEST,
                        format!("Invalid telemetry level `{other}` (expected off, benchmark, or beta_diagnostics)"),
                    );
                }
            };
            g.telemetry.level = norm.to_string();
            g.telemetry.prompted_beta_consent = true;
            if norm != "off" && g.telemetry.install_id.trim().is_empty() {
                g.telemetry.ensure_install_id();
            }
        }
        if let Some(prompted) = req.prompted_beta_consent {
            g.telemetry.prompted_beta_consent = prompted;
        }
        if req.rotate_install_id.unwrap_or(false) {
            g.telemetry.rotate_install_id();
        }
        if let Some(ch) = req.channel.as_deref() {
            let norm_ch = match ch.trim().to_ascii_lowercase().as_str() {
                "beta" => "beta",
                "stable" => "stable",
                "source" => "source",
                _ => "beta",
            };
            g.telemetry.channel = norm_ch.to_string();
        }
        if let Err(e) = g.save() {
            return err_json(StatusCode::INTERNAL_SERVER_ERROR, format!("Failed saving config: {e}"));
        }
        g.clone()
    };
    let db = state.db.clone();
    let view = tokio::task::spawn_blocking(move || telemetry_upload::build_config_view(&db, &updated_cfg))
        .await
        .unwrap_or_else(|_| telemetry_upload::build_config_view(&state.db, &EquinoxConfig::default()));
    (StatusCode::OK, Json(view)).into_response()
}

#[derive(Deserialize, Default)]
struct TelemetryPreviewQuery {
    include_diagnostics: Option<u8>,
}

async fn get_telemetry_preview(
    State(state): State<AppState>,
    Query(q): Query<TelemetryPreviewQuery>,
) -> impl IntoResponse {
    let cfg = {
        let needs_id = state.cfg.read().await.telemetry.install_id.trim().is_empty();
        if needs_id {
            let mut g = state.cfg.write().await;
            if g.telemetry.install_id.trim().is_empty() {
                g.telemetry.ensure_install_id();
                let _ = g.save();
            }
            g.clone()
        } else {
            state.cfg.read().await.clone()
        }
    };
    let include_diag = match q.include_diagnostics {
        Some(1) => true,
        Some(0) => false,
        _ => cfg.telemetry.includes_diagnostics(),
    };
    let db = state.db.clone();
    match tokio::task::spawn_blocking(move || {
        telemetry_upload::build_telemetry_preview(&db, &cfg, include_diag, "preview")
    })
    .await
    {
        Ok(Ok((preview, _))) => (StatusCode::OK, Json(preview)).into_response(),
        Ok(Err(e)) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn get_telemetry_last_sent() -> impl IntoResponse {
    let p = telemetry_upload::last_sent_payload_path();
    if !p.is_file() {
        return (StatusCode::OK, Json(json!({"exists": false, "payload": null}))).into_response();
    }
    match std::fs::read_to_string(&p) {
        Ok(raw) => {
            let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap_or(json!(null));
            (StatusCode::OK, Json(json!({"exists": true, "payload_bytes": raw.len(), "payload": parsed}))).into_response()
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn send_telemetry_now(
    State(state): State<AppState>,
    body: Option<Json<telemetry_upload::SendTelemetryNowReq>>,
) -> impl IntoResponse {
    let req = body.map(|b| b.0).unwrap_or_default();
    let force_manual = req.manual_bundle || req.include_diagnostics;
    let include_diag_override = if req.manual_bundle || req.include_diagnostics {
        Some(true)
    } else {
        None
    };
    match telemetry_upload::flush_telemetry(&state.db, &state.cfg, force_manual, include_diag_override).await {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn get_setup_status(State(state): State<AppState>) -> impl IntoResponse {
    // C17-M03 + C18-M02 + C18-M03: Store status + ALL revision guards inside ONE atomic
    // `"setup:status:v2"` envelope. Serve cached status ONLY when `act_gen`, `setup_rev`, `cfg_rev`,
    // and `install_job (instance_id, revision)` match live state exactly. Return retryable 503 if
    // coherence cannot be established instead of emitting an unvalidated HTTP 200 mixed snapshot!
    let live_job = state.install_job.read().await.clone();
    let live_act_gen = setup::current_activation_generation();
    let live_setup_rev = setup::current_setup_revision();
    let live_cfg_rev = state.cfg.read().await.local_engine.config_revision;
    let installing = live_job.state == "running";
    if !installing {
        if let Some(hit) = warm_cache::get("setup:status:v2") {
            let meta_matches = hit.value.get("act_gen").and_then(|v| v.as_u64()) == Some(live_act_gen)
                && hit.value.get("setup_rev").and_then(|v| v.as_u64()) == Some(live_setup_rev)
                && hit.value.get("cfg_rev").and_then(|v| v.as_u64()) == Some(live_cfg_rev)
                && hit.value.get("job_rev").and_then(|v| v.as_u64()) == Some(live_job.revision)
                && hit.value.get("job_inst").and_then(|v| v.as_str()) == Some(live_job.instance_id.as_str());
            if meta_matches {
                if let Some(status_val) = hit.value.get("status").cloned() {
                    if hit.stale && warm_cache::try_begin_refresh("setup:status:v2") {
                        let st = state.clone();
                        tokio::spawn(async move {
                            let start_epoch = warm_cache::current_epoch();
                            let snap =
                                setup::get_setup_status_coherent(&st.cfg, &st.engine, &st.install_job).await;
                            if snap.coherent && snap.status.install_job.state != "running" {
                                if let Ok(v) = serde_json::to_value(&snap.status) {
                                    warm_cache::put_if_epoch(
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
                                        start_epoch,
                                    );
                                } else {
                                    warm_cache::end_refresh("setup:status:v2");
                                }
                            } else {
                                warm_cache::end_refresh("setup:status:v2");
                            }
                        });
                    }
                    return Json(status_val).into_response();
                }
            }
        }
    }
    warm_cache::record_miss();
    let start_epoch = warm_cache::current_epoch();
    let snap = setup::get_setup_status_coherent(&state.cfg, &state.engine, &state.install_job).await;
    if !snap.coherent {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, "1")],
            Json(json!({ "error": "setup_status_incoherent", "retryable": true })),
        )
            .into_response();
    }
    let val = serde_json::to_value(&snap.status).unwrap_or_else(|_| json!({}));
    if snap.status.install_job.state != "running" {
        warm_cache::put_if_epoch(
            "setup:status:v2",
            json!({
                "status": val.clone(),
                "act_gen": snap.act_gen,
                "setup_rev": snap.setup_rev,
                "cfg_rev": snap.cfg_rev,
                "job_rev": snap.job_rev,
                "job_inst": snap.job_inst,
            }),
            25,
            start_epoch,
        );
    }
    Json(val).into_response()
}

#[derive(Deserialize)]
struct ConnectBody {
    provider: String,
}

async fn connect_provider_oneclick(
    State(state): State<AppState>,
    Json(body): Json<ConnectBody>,
) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    match setup::connect_provider(&body.provider, &cfg, &state.db, &state.tx).await {
        Ok(message) => (StatusCode::OK, Json(json!({"ok": true, "message": message}))).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn activate_ollama_oneclick(State(state): State<AppState>) -> impl IntoResponse {
    match setup::activate_ollama_quick(&state.cfg, &state.engine, &state.db, &state.tx).await {
        Ok(val) => {
            warm_cache::evict_local_engine_caches();
            (StatusCode::OK, Json(val)).into_response()
        }
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn install_qwen4_oneclick(State(state): State<AppState>) -> impl IntoResponse {
    match setup::start_qwen4_install(
        state.cfg.clone(),
        state.engine.clone(),
        state.install_job.clone(),
        state.db.clone(),
        state.tx.clone(),
    )
    .await
    {
        Ok(job) => (StatusCode::ACCEPTED, Json(job)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct InstallModelBody {
    model_id: String,
    #[serde(default)]
    backend: Option<String>,
    #[serde(default)]
    endpoint: Option<String>,
}

async fn install_model_oneclick(
    State(state): State<AppState>,
    Json(body): Json<InstallModelBody>,
) -> impl IntoResponse {
    match setup::install_or_activate_model_with_backend(
        &body.model_id,
        body.backend.as_deref(),
        body.endpoint.as_deref(),
        state.cfg.clone(),
        state.engine.clone(),
        state.install_job.clone(),
        state.db.clone(),
        state.tx.clone(),
    )
    .await
    {
        Ok(job) => {
            warm_cache::evict_local_engine_caches();
            (StatusCode::ACCEPTED, Json(job)).into_response()
        }
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn uninstall_model_oneclick(
    State(state): State<AppState>,
    Json(body): Json<InstallModelBody>,
) -> impl IntoResponse {
    match setup::uninstall_model_with_backend(
        &body.model_id,
        body.backend.as_deref(),
        body.endpoint.as_deref(),
        state.cfg.clone(),
        state.engine.clone(),
        state.db.clone(),
        state.tx.clone(),
    )
    .await
    {
        Ok(res) => {
            warm_cache::evict_local_engine_caches();
            (StatusCode::OK, Json(res)).into_response()
        }
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct RecommendQuery {
    use_case: Option<String>,
    refresh: Option<bool>,
}

async fn recommend_models(
    State(state): State<AppState>,
    Query(q): Query<RecommendQuery>,
) -> impl IntoResponse {
    let uc = q.use_case.as_deref().unwrap_or("for_you").to_string();
    let refresh = q.refresh.unwrap_or(false);
    let cache_key = format!("models:{uc}");
    if !refresh {
        if let Some(hit) = warm_cache::get(&cache_key) {
            if hit.stale && warm_cache::try_begin_refresh(&cache_key) {
                let st = state.clone();
                let uc_c = uc.clone();
                let key_c = cache_key.clone();
                tokio::spawn(async move {
                    let (cfg, start_epoch) = {
                        let g = st.cfg.read().await;
                        (g.clone(), warm_cache::current_epoch())
                    };
                    let res = setup::recommend_catalog(&st.db, &cfg, &st.engine, &uc_c, false).await;
                    if let Ok(v) = serde_json::to_value(&res) {
                        warm_cache::put_if_epoch(&key_c, v, 120, start_epoch);
                    } else {
                        warm_cache::end_refresh(&key_c);
                    }
                });
            }
            return Json(hit.value);
        }
    }
    warm_cache::record_miss();
    let (cfg, start_epoch) = {
        let g = state.cfg.read().await;
        (g.clone(), warm_cache::current_epoch())
    };
    let res = setup::recommend_catalog(&state.db, &cfg, &state.engine, &uc, refresh).await;
    let val = serde_json::to_value(&res).unwrap_or_else(|_| json!({}));
    warm_cache::put_if_epoch(&cache_key, val.clone(), 120, start_epoch);
    Json(val)
}

#[derive(Deserialize)]
struct HfSearchQuery {
    q: String,
}

async fn search_hf_models_api(
    State(state): State<AppState>,
    Query(q): Query<HfSearchQuery>,
) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    let gems = setup::search_hf_models_for_hardware(&cfg, &state.engine, &q.q).await;
    Json(json!({ "gems": gems }))
}

#[derive(Deserialize)]
struct ModelIntelConfigReq {
    artificial_analysis_api_key: Option<String>,
}

async fn update_model_intel_config(
    State(state): State<AppState>,
    Json(req): Json<ModelIntelConfigReq>,
) -> impl IntoResponse {
    let configured = {
        let mut cfg = state.cfg.write().await;
        let clean = req
            .artificial_analysis_api_key
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        match cfg.mutate_locked(|c| {
            c.model_intel.artificial_analysis_api_key = clean.clone();
            Ok(clean.is_some())
        }) {
            Ok(v) => v,
            Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    };
    crate::model_intel::invalidate_intel_cache();
    warm_cache::evict_prefix("models:");
    let _ = state.tx.send(json!({"type": "models_intel_updated"}).to_string());
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "aa_key_configured": configured,
            "message": if configured {
                "Chave da Artificial Analysis salva! Scores ao vivo serão sincronizados."
            } else {
                "Chave removida — mantendo Hugging Face, Aider Polyglot e EvalPlus ativos."
            }
        })),
    )
        .into_response()
}

async fn test_local_oneclick(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    match setup::test_local_engine(&cfg, &state.engine).await {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn get_providers(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    let hw = config::detect_hardware();
    let provs = providers::detect_providers(&cfg).await;
    let engine = state.engine.status(&cfg.local_engine).await;
    let mcp_snippets = bootstrap::build_mcp_snippets(&cfg);
    let qwen4_bootstrap = bootstrap::build_qwen4_bootstrap(&cfg, &hw);

    Json(json!({
        "providers": provs,
        "engine": engine,
        "hardware": hw,
        "local_engine_config": cfg.local_engine.redacted_for_api(),
        "routing_config": cfg.routing,
        "mcp_snippets": mcp_snippets,
        "qwen4_bootstrap": qwen4_bootstrap,
    }))
}

#[derive(Deserialize)]
struct PeerAskBody {
    target_provider: String,
    prompt: String,
    scope: Option<String>,
    cwd: Option<String>,
}

async fn peer_ask(
    State(state): State<AppState>,
    Json(body): Json<PeerAskBody>,
) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    match providers::ask_peer(
        &state.db,
        &cfg,
        &state.engine,
        &body.target_provider,
        "dashboard",
        &body.prompt,
        body.scope.as_deref(),
        body.cwd.as_deref(),
    )
    .await
    {
        Ok((answer, local_tokens, tokens_saved)) => (
            StatusCode::OK,
            Json(json!({
                "provider": body.target_provider,
                "answer": answer,
                "local_tokens": local_tokens,
                "tokens_saved": tokens_saved
            })),
        )
            .into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn start_local_engine(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    match state.engine.start_managed_for_config(&cfg).await {
        Ok(st) => {
            let _ = state.db.log_event(
                "engine",
                "local",
                "Started managed llama-server",
                &format!("Endpoint: {} | Model: {}", st.active_endpoint, st.active_model),
                0,
                0,
            );
            (StatusCode::OK, Json(st)).into_response()
        }
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn unload_local_engine(State(state): State<AppState>) -> impl IntoResponse {
    match state.engine.unload_managed().await {
        Ok(killed) => {
            if killed {
                let _ = state.db.log_event(
                    "engine",
                    "local",
                    "Unloaded local model from VRAM",
                    "Managed llama-server stopped cleanly.",
                    0,
                    0,
                );
            }
            (StatusCode::OK, Json(json!({"unloaded": killed}))).into_response()
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn update_local_engine_config(
    State(state): State<AppState>,
    Json(mut new_le): Json<LocalEngineConfig>,
) -> impl IntoResponse {
    // H-01 + M-06: Parse & strictly validate primary and coder endpoints; require loopback for local presets.
    let primary_require_loopback = new_le.mode != "external";
    new_le.endpoint = match LocalEngineConfig::parse_and_validate_endpoint(
        &new_le.endpoint,
        &new_le.mode,
        primary_require_loopback,
    ) {
        Ok(ep) => ep,
        Err(e) => return err_json(StatusCode::BAD_REQUEST, e.to_string()),
    };

    let norm_coder_backend = new_le
        .coder_backend
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    if let Some(ref b) = norm_coder_backend {
        if !matches!(b.as_str(), "ollama" | "magnitude" | "llama-server" | "lm-studio" | "custom") {
            return err_json(
                StatusCode::BAD_REQUEST,
                format!("Backend coder inválido `{b}` — use `ollama`, `magnitude`, `llama-server`, `lm-studio` ou `custom`."),
            );
        }
    }
    new_le.coder_backend = norm_coder_backend.clone();

    // M-03 + C12-L01: Preserve RAW untrimmed `coder_endpoint` when non-empty (or when containing
    // control characters like trailing `\t` / `\u{0085}`!) so pre-trim control-char rejection in
    // `parse_and_validate_endpoint` is NEVER bypassed by caller `.trim()`!
    let raw_coder_ep = new_le
        .coder_endpoint
        .as_deref()
        .filter(|s| !s.trim().is_empty() || s.chars().any(|c| c.is_control()))
        .map(str::to_string);

    if let Some(ref raw_ep) = raw_coder_ep {
        let coder_require_loopback = norm_coder_backend.as_deref() != Some("custom");
        let norm = match LocalEngineConfig::parse_and_validate_endpoint(
            raw_ep,
            "external",
            coder_require_loopback,
        ) {
            Ok(ep) => ep,
            Err(e) => return err_json(StatusCode::BAD_REQUEST, e.to_string()),
        };
        if let Some(ref b) = norm_coder_backend {
            if let Err(e) = setup::validate_backend_endpoint_consistency(b, &norm) {
                return err_json(StatusCode::BAD_REQUEST, e.to_string());
            }
        }
        new_le.coder_endpoint = Some(norm);
    } else if let Some(ref b) = norm_coder_backend {
        if let Some(def) = LocalEngineConfig::default_endpoint_for_backend(b) {
            new_le.coder_endpoint = Some(def.to_string());
        } else if b == "custom" {
            return err_json(
                StatusCode::BAD_REQUEST,
                "Backend `custom` exige informar um `coder_endpoint` explícito.".to_string(),
            );
        } else {
            new_le.coder_endpoint = None;
        }
    } else {
        new_le.coder_endpoint = None;
    }

    let (saved_le, act_gen) = {
        let mut cfg = state.cfg.write().await;
        // C10-M01: Route full local_engine replacement through shared `commit_local_engine_mutation`
        // so `ACTIVATION_GENERATION` ALWAYS advances under `cfg_lock.write()`, superseding any in-flight download!
        match setup::commit_local_engine_mutation(&mut cfg, |c| {
            // Preserve existing secret keys ONLY when omitted by redacted UI AND canonical endpoint
            // identity (origin + case-sensitive path!) did not change (`H-01` + `H1`).
            let old_primary_id = LocalEngineConfig::canonical_endpoint_identity(&c.local_engine.endpoint);
            let new_primary_id = LocalEngineConfig::canonical_endpoint_identity(&new_le.endpoint);
            if new_le.api_key.is_none() && old_primary_id.is_some() && old_primary_id == new_primary_id {
                new_le.api_key = c.local_engine.api_key.clone();
            }
            let old_eff_coder_id = c.local_engine.effective_coder_identity();
            let new_eff_coder_id = new_le.effective_coder_identity();
            if new_le.coder_api_key.is_none()
                && old_eff_coder_id.is_some()
                && old_eff_coder_id == new_eff_coder_id
            {
                new_le.coder_api_key = c.local_engine.coder_api_key.clone();
            }
            // C11-M01: Preserve on-disk `config_revision` before `commit_local_engine_mutation`
            // increments it monotonically (preventing omitted JSON fields from resetting it to 0!).
            new_le.config_revision = c.local_engine.config_revision;
            c.local_engine = new_le;
            Ok(c.local_engine.clone())
        }) {
            Ok(pair) => pair,
            Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    };
    warm_cache::evict_local_engine_caches();
    let st = state.engine.status(&saved_le).await;
    let superseded = setup::current_activation_generation() != act_gen;
    (
        StatusCode::OK,
        Json(json!({
            "local_engine": saved_le.redacted_for_api(),
            "status": st,
            "instance_id": setup::daemon_instance_id(),
            "activation_generation": act_gen,
            "superseded": superseded
        })),
    )
        .into_response()
}

async fn start_magnitude_oneclick(State(state): State<AppState>) -> impl IntoResponse {
    match setup::ensure_magnitude_installed_and_started(&state.engine, &state.install_job, &state.tx).await {
        Ok(true) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "online": true,
                "message": "Magnitude pronto e online em http://127.0.0.1:10100."
            })),
        )
            .into_response(),
        Ok(false) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "ok": false,
                "online": false,
                "error": "Magnitude instalado, mas não respondeu em :10100 ainda. Tente novamente."
            })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "ok": false,
                "online": false,
                "error": e.to_string()
            })),
        )
            .into_response(),
    }
}

async fn configure_dual_lane_api(
    State(state): State<AppState>,
    Json(req): Json<setup::DualLaneConfigReq>,
) -> impl IntoResponse {
    // C10-M02 + C11-M02: Single-probed dual-lane configuration whose `superseded` flag is evaluated
    // AFTER the sole async status probe completes, scoped by `instance_id` for restart-safe watermarks!
    match setup::configure_dual_lane_with_status(&state.cfg, &state.engine, &state.tx, req).await {
        Ok((saved_le, st, act_gen, superseded)) => {
            warm_cache::evict_local_engine_caches();
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "superseded": superseded,
                    "instance_id": setup::daemon_instance_id(),
                    "activation_generation": act_gen,
                    "local_engine": saved_le.redacted_for_api(),
                    "status": st,
                    "dual_lane_active": saved_le.is_dual_lane_active()
                })),
            )
                .into_response()
        }
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn serve_embedded_ui(uri: Uri) -> Response {
    let req_path = uri.path().trim_start_matches('/');
    let asset_path = if req_path.is_empty() {
        "index.html"
    } else {
        req_path
    };

    if let Some(file) = WebAssets::get(asset_path) {
        let mime = mime_guess::from_path(asset_path).first_or_octet_stream();
        let cache_ctl = if asset_path.starts_with("assets/") {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        };
        return (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, mime.as_ref()),
                (header::CACHE_CONTROL, cache_ctl),
                (header::REFERRER_POLICY, "no-referrer"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            file.data.into_owned(),
        )
            .into_response();
    }

    // SPA fallback to index.html
    if let Some(index) = WebAssets::get("index.html") {
        return (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (header::CACHE_CONTROL, "no-cache"),
                (header::REFERRER_POLICY, "no-referrer"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            index.data.into_owned(),
        )
            .into_response();
    }

    (StatusCode::NOT_FOUND, "Equinox UI asset not found").into_response()
}

fn err_json(status: StatusCode, msg: String) -> Response {
    (status, Json(json!({"error": msg}))).into_response()
}

// ============================================================================
// EQUINOX v2.0 HANDLERS (Benchmarks, Context Diet, Attention, Insights, SSOT, Audit)
// ============================================================================

#[derive(Deserialize)]
struct BenchmarkQuery {
    days: Option<u32>,
    category: Option<String>,
}

async fn get_benchmarks(
    State(state): State<AppState>,
    Query(q): Query<BenchmarkQuery>,
) -> impl IntoResponse {
    let days = q.days.unwrap_or(7).clamp(1, 90);
    let cat = q.category.clone();
    let cat_key = cat.as_deref().unwrap_or("all");
    let cache_key = format!("benchmarks:{days}:{cat_key}");
    if let Some(hit) = warm_cache::get(&cache_key) {
        if hit.stale && warm_cache::try_begin_refresh(&cache_key) {
            let db = state.db.clone();
            let cat_c = cat.clone();
            let key_c = cache_key.clone();
            tokio::spawn(async move {
                if let Ok(rep) = tokio::task::spawn_blocking(move || {
                    insights::compute_benchmark_report(&db, days, cat_c.as_deref())
                })
                .await
                {
                    if let Ok(v) = serde_json::to_value(&rep) {
                        warm_cache::put(&key_c, v, 55);
                        return;
                    }
                }
                warm_cache::end_refresh(&key_c);
            });
        }
        return (StatusCode::OK, Json(hit.value)).into_response();
    }
    warm_cache::record_miss();
    let db = state.db.clone();
    match tokio::task::spawn_blocking(move || insights::compute_benchmark_report(&db, days, cat.as_deref())).await {
        Ok(report) => {
            if let Ok(v) = serde_json::to_value(&report) {
                warm_cache::put(&cache_key, v.clone(), 55);
                (StatusCode::OK, Json(v)).into_response()
            } else {
                (StatusCode::OK, Json(report)).into_response()
            }
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn get_context_diet(State(state): State<AppState>) -> impl IntoResponse {
    if let Some(hit) = warm_cache::get("context_diet") {
        if hit.stale && warm_cache::try_begin_refresh("context_diet") {
            let db = state.db.clone();
            tokio::spawn(async move {
                if let Ok(audit) = tokio::task::spawn_blocking(move || insights::audit_context_diet(&db)).await {
                    if let Ok(v) = serde_json::to_value(&audit) {
                        warm_cache::put("context_diet", v, 55);
                        return;
                    }
                }
                warm_cache::end_refresh("context_diet");
            });
        }
        return (StatusCode::OK, Json(hit.value)).into_response();
    }
    warm_cache::record_miss();
    let db = state.db.clone();
    match tokio::task::spawn_blocking(move || insights::audit_context_diet(&db)).await {
        Ok(audit) => {
            if let Ok(v) = serde_json::to_value(&audit) {
                warm_cache::put("context_diet", v.clone(), 55);
                (StatusCode::OK, Json(v)).into_response()
            } else {
                (StatusCode::OK, Json(audit)).into_response()
            }
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn get_attention_radar(State(state): State<AppState>) -> impl IntoResponse {
    let db = state.db.clone();
    match tokio::task::spawn_blocking(move || insights::compute_attention_radar(&db)).await {
        Ok(radar) => (StatusCode::OK, Json(radar)).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn get_insights_overview(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    let history = state.db.list_insight_reports(12).unwrap_or_default();
    let latest_full: Option<insights::FullInsightReport> = history
        .first()
        .and_then(|row| serde_json::from_str(&row.payload_json).ok());
    let history_meta: Vec<Value> = history
        .iter()
        .map(|h| {
            json!({
                "id": h.id,
                "window_days": h.window_days,
                "generated_by_model": h.generated_by_model,
                "trigger_source": h.trigger_source,
                "headline": h.headline,
                "html_path": h.html_path,
                "created_at": h.created_at
            })
        })
        .collect();

    Json(json!({
        "latest": latest_full,
        "history": history_meta,
        "config": {
            "idle_insights_enabled": cfg.routing.idle_insights_enabled,
            "idle_insights_min_idle_mins": cfg.routing.idle_insights_min_idle_mins,
            "idle_insights_cooldown_hours": cfg.routing.idle_insights_cooldown_hours,
        }
    }))
}

#[derive(Deserialize)]
struct GenerateInsightsBody {
    days: Option<u32>,
}

async fn generate_insights_now(
    State(state): State<AppState>,
    Json(body): Json<GenerateInsightsBody>,
) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    let days = body.days.unwrap_or(7).clamp(1, 30);
    match insights::generate_insight_report(
        &state.db,
        &cfg,
        &state.engine,
        &state.tx,
        days,
        "manual",
    )
    .await
    {
        Ok(rep) => (StatusCode::OK, Json(rep)).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct InsightsConfigBody {
    idle_insights_enabled: Option<bool>,
    idle_insights_min_idle_mins: Option<u64>,
    idle_insights_cooldown_hours: Option<u64>,
}

async fn update_insights_config(
    State(state): State<AppState>,
    Json(body): Json<InsightsConfigBody>,
) -> impl IntoResponse {
    let mut cfg = state.cfg.write().await;
    if let Err(e) = cfg.mutate_locked(|c| {
        if let Some(en) = body.idle_insights_enabled {
            c.routing.idle_insights_enabled = en;
        }
        if let Some(m) = body.idle_insights_min_idle_mins {
            c.routing.idle_insights_min_idle_mins = m.clamp(5, 120);
        }
        if let Some(h) = body.idle_insights_cooldown_hours {
            c.routing.idle_insights_cooldown_hours = h.clamp(1, 72);
        }
        Ok(())
    }) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "idle_insights_enabled": cfg.routing.idle_insights_enabled,
            "idle_insights_min_idle_mins": cfg.routing.idle_insights_min_idle_mins,
            "idle_insights_cooldown_hours": cfg.routing.idle_insights_cooldown_hours,
        })),
    )
        .into_response()
}

async fn get_latest_insights_html(State(state): State<AppState>) -> Response {
    match state.db.latest_insight_report() {
        Ok(Some(row)) => serve_insight_row_html(&row),
        _ => {
            // Generate a fast deterministic report on the fly so the HTML button ALWAYS works!
            let bm = insights::compute_benchmark_report(&state.db, 7, None);
            let diet = insights::audit_context_diet(&state.db);
            let narr = insights::build_deterministic_narrative(&bm, &diet);
            let full = insights::FullInsightReport {
                id: "live".into(),
                window_days: 7,
                generated_by_model: "equinox-live".into(),
                trigger_source: "manual".into(),
                created_at: chrono::Utc::now().to_rfc3339(),
                html_path: None,
                benchmark: bm,
                context_diet: diet,
                narrative: narr,
            };
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                insights::render_insights_html(&full),
            )
                .into_response()
        }
    }
}

async fn get_insights_html_by_id(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match state.db.get_insight_report(&id) {
        Ok(Some(row)) => serve_insight_row_html(&row),
        _ => (StatusCode::NOT_FOUND, "Relatório não encontrado").into_response(),
    }
}

fn serve_insight_row_html(row: &crate::db::InsightReportRow) -> Response {
    if let Some(ref p) = row.html_path {
        if let Ok(html) = std::fs::read_to_string(p) {
            return (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                html,
            )
                .into_response();
        }
    }
    if let Ok(full) = serde_json::from_str::<insights::FullInsightReport>(&row.payload_json) {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            insights::render_insights_html(&full),
        )
            .into_response();
    }
    (StatusCode::INTERNAL_SERVER_ERROR, "Falha ao renderizar HTML").into_response()
}

// ---------- SSOT Rule Hub Handlers ----------

async fn list_ssot_rules(State(state): State<AppState>) -> impl IntoResponse {
    match state.db.list_ssot_rules() {
        Ok(rules) => (StatusCode::OK, Json(json!({ "rules": rules }))).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct CreateRuleBody {
    title: String,
    content: String,
    scope: Option<String>,
    source: Option<String>,
}

async fn create_ssot_rule(
    State(state): State<AppState>,
    Json(body): Json<CreateRuleBody>,
) -> impl IntoResponse {
    if body.title.trim().is_empty() || body.content.trim().is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "Título e conteúdo são obrigatórios.".into());
    }
    let rule = match state.db.insert_ssot_rule(
        &body.title,
        &body.content,
        body.scope.as_deref().unwrap_or("global"),
        body.source.as_deref().unwrap_or("user"),
    ) {
        Ok(r) => r,
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let sync = setup::sync_ssot_rules_to_providers(&state.db, &state.tx).ok();
    (StatusCode::CREATED, Json(json!({ "rule": rule, "sync": sync }))).into_response()
}

async fn toggle_ssot_rule(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<ToggleBoolBody>,
) -> impl IntoResponse {
    match state.db.toggle_ssot_rule(&id, body.enabled) {
        Ok(true) => {
            let sync = setup::sync_ssot_rules_to_providers(&state.db, &state.tx).ok();
            (StatusCode::OK, Json(json!({ "ok": true, "sync": sync }))).into_response()
        }
        Ok(false) => err_json(StatusCode::NOT_FOUND, "Regra não encontrada".into()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn delete_ssot_rule(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.db.delete_ssot_rule(&id) {
        Ok(true) => {
            let sync = setup::sync_ssot_rules_to_providers(&state.db, &state.tx).ok();
            (StatusCode::OK, Json(json!({ "ok": true, "sync": sync }))).into_response()
        }
        Ok(false) => err_json(StatusCode::NOT_FOUND, "Regra não encontrada".into()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn sync_ssot_rules(State(state): State<AppState>) -> impl IntoResponse {
    match setup::sync_ssot_rules_to_providers(&state.db, &state.tx) {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

// ---------- Pillar 6: 1-Round Bounded Diff Audit ----------

#[derive(Deserialize)]
struct AuditDiffBody {
    reviewer: Option<String>,
}

async fn audit_work_order_diff(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<AuditDiffBody>,
) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    let reviewer = body.reviewer.as_deref().unwrap_or("local");
    match worker::audit_work_order_diff(
        &state.db,
        &cfg,
        &state.engine,
        &state.tx,
        &id,
        reviewer,
    )
    .await
    {
        Ok(report) => (StatusCode::OK, Json(report)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn compress_context_api(
    State(state): State<AppState>,
    Json(req): Json<worker::CompressContextReq>,
) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    match worker::compress_context(&state.db, &cfg, &state.engine, &state.tx, req).await {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

// ---------- Equinox v3.0: RTK CLI Filter, Meta-MCP Gateway, 5h Quota Radar & Waterfall ----------

async fn get_filter_stats(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    let (cmds_7d, saved_7d) = state.db.filter_savings_stats(7).unwrap_or((0, 0));
    let (cmds_30d, saved_30d) = state.db.filter_savings_stats(30).unwrap_or((0, 0));
    Json(json!({
        "cli_filter_enabled": cfg.routing.cli_filter_enabled,
        "commands_7d": cmds_7d,
        "tokens_saved_7d": saved_7d,
        "commands_30d": cmds_30d,
        "tokens_saved_30d": saved_30d,
    }))
}

#[derive(Deserialize)]
struct FilterPreviewBody {
    command: String,
    cwd: Option<String>,
}

async fn preview_filter_command(
    State(state): State<AppState>,
    Json(body): Json<FilterPreviewBody>,
) -> impl IntoResponse {
    let db = state.db.clone();
    let cmd = body.command;
    let cwd = body.cwd;
    match tokio::task::spawn_blocking(move || {
        filter::run_filtered_command(&cmd, cwd.as_deref(), "dashboard", Some(&db))
    })
    .await
    {
        Ok(Ok(exec)) => (StatusCode::OK, Json(exec)).into_response(),
        Ok(Err(e)) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn update_filter_config(
    State(state): State<AppState>,
    Json(body): Json<ToggleBoolBody>,
) -> impl IntoResponse {
    let mut cfg = state.cfg.write().await;
    if let Err(e) = cfg.mutate_locked(|c| {
        c.routing.cli_filter_enabled = body.enabled;
        Ok(())
    }) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "cli_filter_enabled": cfg.routing.cli_filter_enabled })),
    )
        .into_response()
}

async fn get_mcp_gateway(State(state): State<AppState>) -> impl IntoResponse {
    let db = state.db.clone();
    match tokio::task::spawn_blocking(move || mcp_gateway::get_gateway_overview(&db)).await {
        Ok(Ok(ov)) => (StatusCode::OK, Json(ov)).into_response(),
        Ok(Err(e)) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn scan_mcp_gateway(State(state): State<AppState>) -> impl IntoResponse {
    let db = state.db.clone();
    match tokio::task::spawn_blocking(move || mcp_gateway::scan_provider_mcps(&db)).await {
        Ok(Ok(ov)) => (StatusCode::OK, Json(ov)).into_response(),
        Ok(Err(e)) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn index_mcp_gateway_server(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match mcp_gateway::index_gateway_server(&state.db, &id).await {
        Ok(count) => (StatusCode::OK, Json(json!({ "ok": true, "tool_count": count }))).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct GatewayProviderBody {
    provider: String,
    server_names: Option<Vec<String>>,
}

async fn absorb_mcp_gateway(
    State(state): State<AppState>,
    Json(body): Json<GatewayProviderBody>,
) -> impl IntoResponse {
    match mcp_gateway::absorb_provider_mcps(&state.db, &state.tx, &body.provider, body.server_names) {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn restore_mcp_gateway(
    State(state): State<AppState>,
    Json(body): Json<GatewayProviderBody>,
) -> impl IntoResponse {
    match mcp_gateway::restore_provider_mcps(&state.db, &state.tx, &body.provider) {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn get_quota_radar(State(state): State<AppState>) -> impl IntoResponse {
    let db = state.db.clone();
    let cfg = state.cfg.read().await.clone();
    match tokio::task::spawn_blocking(move || insights::compute_quota_radar(&db, &cfg)).await {
        Ok(rep) => (StatusCode::OK, Json(rep)).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct WaterfallQuery {
    provider: String,
    session_id: String,
}

async fn get_session_waterfall(Query(q): Query<WaterfallQuery>) -> impl IntoResponse {
    match tokio::task::spawn_blocking(move || {
        insights::compute_session_waterfall(&q.provider, &q.session_id)
    })
    .await
    {
        Ok(Ok(rep)) => (StatusCode::OK, Json(rep)).into_response(),
        Ok(Err(e)) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct GranularQuery {
    days: Option<u32>,
}

async fn get_granular_usage(Query(q): Query<GranularQuery>) -> impl IntoResponse {
    let days = q.days.unwrap_or(30).clamp(1, 90);
    let cache_key = format!("granular:{days}");
    if let Some(hit) = warm_cache::get(&cache_key) {
        if hit.stale && warm_cache::try_begin_refresh(&cache_key) {
            let key_c = cache_key.clone();
            tokio::spawn(async move {
                if let Ok(rep) = tokio::task::spawn_blocking(move || {
                    telemetry::compute_granular_usage_report(days)
                })
                .await
                {
                    if let Ok(v) = serde_json::to_value(&rep) {
                        warm_cache::put(&key_c, v, 45);
                        return;
                    }
                }
                warm_cache::end_refresh(&key_c);
            });
        }
        return (StatusCode::OK, Json(hit.value)).into_response();
    }
    warm_cache::record_miss();
    match tokio::task::spawn_blocking(move || telemetry::compute_granular_usage_report(days)).await {
        Ok(rep) => {
            if let Ok(v) = serde_json::to_value(&rep) {
                warm_cache::put(&cache_key, v.clone(), 45);
                return (StatusCode::OK, Json(v)).into_response();
            }
            (StatusCode::OK, Json(rep)).into_response()
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// ---------- Equinox v3.0: Kaizen PDCA Engine & AutoResearch ----------

async fn get_kaizen_dashboard(State(state): State<AppState>) -> impl IntoResponse {
    if let Some(hit) = warm_cache::get("kaizen") {
        if hit.stale && warm_cache::try_begin_refresh("kaizen") {
            let db = state.db.clone();
            tokio::spawn(async move {
                if let Ok(dash) = tokio::task::spawn_blocking(move || kaizen::compute_kaizen_dashboard(&db)).await {
                    if let Ok(v) = serde_json::to_value(&dash) {
                        warm_cache::put("kaizen", v, 55);
                        return;
                    }
                }
                warm_cache::end_refresh("kaizen");
            });
        }
        return (StatusCode::OK, Json(hit.value)).into_response();
    }
    warm_cache::record_miss();
    let db = state.db.clone();
    match tokio::task::spawn_blocking(move || kaizen::compute_kaizen_dashboard(&db)).await {
        Ok(dash) => {
            if let Ok(v) = serde_json::to_value(&dash) {
                warm_cache::put("kaizen", v.clone(), 55);
                (StatusCode::OK, Json(v)).into_response()
            } else {
                (StatusCode::OK, Json(dash)).into_response()
            }
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn create_kaizen_experiment(
    State(state): State<AppState>,
    Json(req): Json<kaizen::CreateExperimentReq>,
) -> impl IntoResponse {
    match kaizen::create_experiment(&state.db, &state.tx, req) {
        Ok(exp) => (StatusCode::CREATED, Json(exp)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn evaluate_kaizen_experiments(State(state): State<AppState>) -> impl IntoResponse {
    let db = state.db.clone();
    match tokio::task::spawn_blocking(move || kaizen::evaluate_all_experiments(&db)).await {
        Ok(Ok(list)) => (StatusCode::OK, Json(json!({ "experiments": list }))).into_response(),
        Ok(Err(e)) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn revert_kaizen_experiment(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match kaizen::revert_experiment(&state.db, &state.tx, &id) {
        Ok(exp) => (StatusCode::OK, Json(exp)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn distill_kaizen_corrections(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    match kaizen::distill_user_corrections(&state.db, &cfg, &state.engine).await {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn run_brain_hygiene(State(state): State<AppState>) -> impl IntoResponse {
    match kaizen::run_brain_hygiene(&state.db) {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn run_autoresearch_now(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    match kaizen::run_autoresearch_shootout(&state.db, &cfg, &state.engine, &state.tx, "manual")
        .await
    {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

// ---------- Equinox v3.0: Orchestrator (File Leases, Agent Inbox & Mission DAG) ----------

async fn get_orchestrator_overview(State(state): State<AppState>) -> impl IntoResponse {
    let leases = state.db.list_active_leases(None).unwrap_or_default();
    // P1-04: Always include up to 50 unread messages FIRST (matching Hub badge) then backfill recent read messages up to 50!
    let mut messages = state
        .db
        .list_agent_messages_with_generation(None, true, 50)
        .unwrap_or_default();
    if messages.len() < 50 {
        let mut seen: std::collections::HashSet<String> =
            messages.iter().map(|m| m.message.id.clone()).collect();
        for m in state
            .db
            .list_agent_messages_with_generation(None, false, 50)
            .unwrap_or_default()
        {
            if messages.len() >= 50 {
                break;
            }
            if seen.insert(m.message.id.clone()) {
                messages.push(m);
            }
        }
    }
    let missions = orchestrator::list_missions_with_nodes(&state.db, 15).unwrap_or_default();
    Json(json!({
        "leases": leases,
        "messages": messages,
        "missions": missions,
    }))
}

async fn get_orchestrator_topology(State(state): State<AppState>) -> impl IntoResponse {
    if let Some(hit) = warm_cache::get("topology") {
        if hit.stale && warm_cache::try_begin_refresh("topology") {
            let db = state.db.clone();
            let cfg_lock = state.cfg.clone();
            let engine = state.engine.clone();
            tokio::spawn(async move {
                let (cfg, start_epoch, cache_epoch) = {
                    let g = cfg_lock.read().await;
                    (g.clone(), EquinoxConfig::quota_cache_epoch(), warm_cache::current_epoch())
                };
                let snap =
                    orchestrator::build_live_topology_snapshot_with_epoch(&db, &cfg, &engine, start_epoch)
                        .await;
                if let Ok(v) = serde_json::to_value(&snap) {
                    if EquinoxConfig::publish_if_quota_epoch(start_epoch, || {
                        warm_cache::put_if_epoch("topology", v, 15, cache_epoch);
                    }) {
                        return;
                    }
                }
                warm_cache::end_refresh("topology");
            });
        }
        return (StatusCode::OK, Json(hit.value)).into_response();
    }
    warm_cache::record_miss();
    let (cfg, start_epoch, cache_epoch) = {
        let g = state.cfg.read().await;
        (g.clone(), EquinoxConfig::quota_cache_epoch(), warm_cache::current_epoch())
    };
    let snap = orchestrator::build_live_topology_snapshot_with_epoch(
        &state.db,
        &cfg,
        &state.engine,
        start_epoch,
    )
    .await;
    if let Ok(v) = serde_json::to_value(&snap) {
        let vc = v.clone();
        EquinoxConfig::publish_if_quota_epoch(start_epoch, || {
            warm_cache::put_if_epoch("topology", vc, 15, cache_epoch);
        });
        return (StatusCode::OK, Json(v)).into_response();
    }
    (StatusCode::OK, Json(snap)).into_response()
}

async fn acquire_orchestrator_leases(
    State(state): State<AppState>,
    Json(req): Json<orchestrator::AcquireLeaseReq>,
) -> impl IntoResponse {
    match orchestrator::acquire_file_leases(&state.db, &state.tx, req) {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn release_orchestrator_lease(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.db.delete_file_lease(&id) {
        Ok(ok) => (StatusCode::OK, Json(json!({ "ok": ok }))).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn send_orchestrator_message(
    State(state): State<AppState>,
    Json(req): Json<orchestrator::SendAgentMsgReq>,
) -> impl IntoResponse {
    match orchestrator::send_agent_message(&state.db, &state.tx, req) {
        Ok(msg) => (StatusCode::CREATED, Json(msg)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct AckMsgBody {
    status: Option<String>,
    #[serde(default)]
    session_claim_token: Option<String>,
    #[serde(default)]
    expected_generation: Option<i64>,
}

async fn ack_orchestrator_message(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<AckMsgBody>,
) -> impl IntoResponse {
    let st = body.status.as_deref().unwrap_or("ack").trim();
    // H47-03: Validate REST message status against explicit allowlist (`unread` | `read` | `ack`).
    if !matches!(st, "unread" | "read" | "ack") {
        return err_json(
            StatusCode::BAD_REQUEST,
            format!("Status de mensagem inválido `{st}` — valores permitidos: `unread`, `read`, `ack`."),
        );
    }
    match state.db.mark_agent_message_status_authorized_gen(
        &id,
        st,
        body.session_claim_token.as_deref(),
        body.expected_generation,
    ) {
        Ok(crate::db::MarkMessageStatusOutcome::Updated) => {
            crate::master_relay::sync_urgent_inbox_disk_cache(&state.db);
            (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
        }
        Ok(crate::db::MarkMessageStatusOutcome::NotFound) => {
            (StatusCode::OK, Json(json!({ "ok": false }))).into_response()
        }
        Ok(crate::db::MarkMessageStatusOutcome::ProtectedDeliveryConflict(reason)) => {
            err_json(StatusCode::CONFLICT, reason)
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn get_master_relay_status(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    Json(crate::master_relay::get_status(&state.db, &cfg))
}

async fn spawn_master_session(
    State(state): State<AppState>,
    Json(req): Json<crate::master_relay::SpawnSessionReq>,
) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    match crate::master_relay::spawn_provider_session(
        state.db.clone(),
        cfg,
        state.engine.clone(),
        state.tx.clone(),
        req,
    )
    .await
    {
        Ok(sess) => (StatusCode::ACCEPTED, Json(sess)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct DispatchQueueQuery {
    provider: Option<String>,
    /// H38-02 + Operational non-claiming peek: when `true`, returns credential-free observational
    /// queued items without acquiring collector claims or mutating Relay heartbeat!
    peek: Option<bool>,
}

async fn get_master_dispatch_queue(
    State(state): State<AppState>,
    Query(q): Query<DispatchQueueQuery>,
) -> impl IntoResponse {
    if q.peek == Some(true) {
        return match state
            .db
            .list_queued_dispatches_peek(q.provider.as_deref(), 20)
        {
            Ok(items) => {
                Json(json!({ "items": items, "count": items.len(), "peek": true })).into_response()
            }
            Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        };
    }
    if q.provider
        .as_deref()
        .map(|p| p.eq_ignore_ascii_case("gemini") || p.eq_ignore_ascii_case("antigravity"))
        .unwrap_or(false)
    {
        crate::master_relay::record_antigravity_relay_heartbeat();
    }
    match crate::master_relay::try_list_validated_queued_dispatches(
        &state.db,
        &state.tx,
        q.provider.as_deref(),
        20,
    ) {
        Ok(items) => Json(json!({ "items": items, "count": items.len() })).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize, Default)]
struct RearmMessageBody {
    #[serde(default)]
    expected_generation: Option<i64>,
}

/// H39-02 + H40-01 + M46-01 + CL-L39-03: Explicit operator recovery endpoint to re-arm a message
/// whose prior Relay delivery ended in `'uncertain_timeout'` / `'failed_after_handoff'`, OR an
/// ownerless ambiguous staged legacy mission with matching `expected_generation`, persisting durable
/// rearm provenance AND clearing live Watchdog promotion/cooldown state immediately after commit!
async fn rearm_orchestrator_message(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let expected_generation = if body.iter().all(|b| b.is_ascii_whitespace()) {
        None
    } else {
        match serde_json::from_slice::<RearmMessageBody>(&body) {
            Ok(parsed) => parsed.expected_generation,
            Err(e) => {
                return err_json(
                    StatusCode::BAD_REQUEST,
                    format!("Corpo JSON inválido para `/rearm`: {e}"),
                )
                .into_response();
            }
        }
    };
    match crate::master_relay::rearm_message_delivery_and_clear_watchdog_with_expected(
        &state.db,
        &state.tx,
        &id,
        expected_generation,
    ) {
        Ok(true) => Json(json!({ "ok": true, "rearmed": true, "message_id": id })).into_response(),
        Ok(false) => err_json(
            StatusCode::CONFLICT,
            "Mensagem não está em estado elegível para rearmamento (`uncertain_timeout`, `failed_after_handoff`, ou legado ambíguo com `expected_generation` correspondente).".to_string(),
        )
        .into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn ack_master_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<crate::master_relay::AckSpawnedSessionReq>,
) -> impl IntoResponse {
    use crate::db::SessionTransitionError;
    match crate::master_relay::ack_spawned_session(&state.db, &state.tx, &id, req) {
        Ok(sess) => (StatusCode::OK, Json(sess)).into_response(),
        Err(e) => {
            let status = match &e {
                SessionTransitionError::NotFound(_) => StatusCode::NOT_FOUND,
                SessionTransitionError::InvalidStatus(_) => StatusCode::BAD_REQUEST,
                SessionTransitionError::ExternallyUnmanaged { .. } => StatusCode::FORBIDDEN,
                SessionTransitionError::IllegalTransition { .. }
                | SessionTransitionError::ClaimConflict { .. }
                | SessionTransitionError::ExternalSessionConflict { .. }
                | SessionTransitionError::CheckoutInvalidated { .. } => StatusCode::CONFLICT,
                SessionTransitionError::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            err_json(status, e.to_string())
        }
    }
}

async fn toggle_master_watchdog(
    State(state): State<AppState>,
    Json(req): Json<crate::master_relay::ToggleWatchdogReq>,
) -> impl IntoResponse {
    let enabled = crate::master_relay::set_auto_wake_enabled(req.auto_wake_enabled);
    let _ = state.tx.send(json!({"type": "master_relay_updated", "auto_wake": enabled}).to_string());
    let cfg = state.cfg.read().await.clone();
    Json(crate::master_relay::get_status(&state.db, &cfg))
}

async fn trigger_master_watchdog_patrol(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    crate::master_relay::run_watchdog_patrol_once(&state.db, &cfg, &state.engine, &state.tx).await;
    Json(crate::master_relay::get_status(&state.db, &cfg))
}

async fn create_orchestrator_mission(
    State(state): State<AppState>,
    Json(req): Json<orchestrator::CreateMissionReq>,
) -> impl IntoResponse {
    match orchestrator::create_mission_with_nodes(&state.db, &state.tx, req) {
        Ok(m) => (StatusCode::CREATED, Json(m)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct PlanMissionBody {
    title: String,
    objective: String,
    repo_path: String,
}

async fn plan_orchestrator_mission(
    State(state): State<AppState>,
    Json(body): Json<PlanMissionBody>,
) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    match orchestrator::plan_mission_beads(
        &state.db,
        &cfg,
        &state.engine,
        &state.tx,
        &body.title,
        &body.objective,
        &body.repo_path,
    )
    .await
    {
        Ok(m) => (StatusCode::CREATED, Json(m)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn dispatch_orchestrator_mission_wave(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    match orchestrator::dispatch_ready_wave(&state.db, &cfg, &state.engine, &state.tx, &id).await {
        Ok(dispatched) => (StatusCode::OK, Json(json!({ "dispatched": dispatched }))).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn delete_orchestrator_mission(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.db.delete_mission(&id) {
        Ok(ok) => (StatusCode::OK, Json(json!({ "ok": ok }))).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// ---------- EQUINOX v4.0 STUDIO: OMBRO, PARTITURAS, PROJECT NOTES & REMOTE PWA ----------

async fn get_ombro_snapshot(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    let snap = ombro::build_ombro_snapshot(&state.db, &cfg, &state.engine, false).await;
    Json(snap)
}

async fn refresh_ombro_with_gpu(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    let snap = ombro::build_ombro_snapshot(&state.db, &cfg, &state.engine, true).await;
    Json(snap)
}

async fn list_mission_templates(State(state): State<AppState>) -> impl IntoResponse {
    match orchestrator::ensure_default_templates(&state.db) {
        Ok(items) => (StatusCode::OK, Json(json!({ "items": items }))).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn save_mission_template(
    State(state): State<AppState>,
    Json(req): Json<orchestrator::SaveTemplateReq>,
) -> impl IntoResponse {
    match orchestrator::save_custom_template(&state.db, req) {
        Ok(tpl) => (StatusCode::CREATED, Json(tpl)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn launch_mission_template(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<orchestrator::LaunchTemplateReq>,
) -> impl IntoResponse {
    match orchestrator::launch_template(&state.db, &state.tx, &id, req) {
        Ok(mission) => (StatusCode::CREATED, Json(mission)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn delete_mission_template(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.db.delete_mission_template(&id) {
        Ok(ok) => (StatusCode::OK, Json(json!({ "ok": ok }))).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct NotesQuery {
    repo_path: Option<String>,
}

async fn list_project_notes(Query(q): Query<NotesQuery>) -> impl IntoResponse {
    match orchestrator::list_project_notes(q.repo_path.as_deref()) {
        Ok(items) => (StatusCode::OK, Json(json!({ "items": items }))).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct SaveNoteBody {
    repo_path: Option<String>,
    name: String,
    content: String,
}

async fn save_project_note(Json(body): Json<SaveNoteBody>) -> impl IntoResponse {
    match orchestrator::save_project_note(body.repo_path.as_deref(), &body.name, &body.content) {
        Ok(note) => (StatusCode::OK, Json(note)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn delete_project_note(
    Path(name): Path<String>,
    Query(q): Query<NotesQuery>,
) -> impl IntoResponse {
    match orchestrator::delete_project_note(q.repo_path.as_deref(), &name) {
        Ok(ok) => (StatusCode::OK, Json(json!({ "ok": ok }))).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn get_remote_status(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    Json(remote::build_remote_status(&cfg))
}

#[derive(Deserialize)]
struct RemoteConfigBody {
    enabled: Option<bool>,
    ombro_notifications: Option<bool>,
}

async fn update_remote_config(
    State(state): State<AppState>,
    Json(body): Json<RemoteConfigBody>,
) -> impl IntoResponse {
    let status = {
        let mut cfg = state.cfg.write().await;
        match cfg.mutate_locked(|c| {
            if let Some(en) = body.enabled {
                c.remote.enabled = en;
                if en && c.server.host == "127.0.0.1" {
                    c.server.host = "0.0.0.0".to_string();
                } else if !en && c.server.host == "0.0.0.0" {
                    c.server.host = "127.0.0.1".to_string();
                }
            }
            if let Some(notif) = body.ombro_notifications {
                c.remote.ombro_notifications = notif;
            }
            Ok(remote::build_remote_status(c))
        }) {
            Ok(st) => st,
            Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    };
    (StatusCode::OK, Json(status)).into_response()
}

async fn rotate_remote_credentials(State(state): State<AppState>) -> impl IntoResponse {
    let status = {
        let mut cfg = state.cfg.write().await;
        match cfg.mutate_locked(|c| {
            let (pin, token) = remote::generate_fresh_pin_and_token();
            c.remote.pin = pin;
            c.remote.token = token;
            Ok(remote::build_remote_status(c))
        }) {
            Ok(st) => st,
            Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    };
    (StatusCode::OK, Json(status)).into_response()
}

#[derive(Deserialize)]
struct RemotePairBody {
    pin: String,
}

async fn pair_remote_device(
    State(state): State<AppState>,
    Json(body): Json<RemotePairBody>,
) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    if !cfg.remote.enabled {
        return err_json(StatusCode::FORBIDDEN, "Acesso remoto desativado.".into());
    }
    if body.pin.trim() == cfg.remote.pin {
        (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "token": cfg.remote.token,
            })),
        )
            .into_response()
    } else {
        err_json(StatusCode::UNAUTHORIZED, "PIN incorreto.".into())
    }
}

async fn serve_pwa_manifest() -> impl IntoResponse {
    let manifest = json!({
        "name": "Equinox Studio",
        "short_name": "Equinox",
        "description": "Suas IAs trabalhando juntas — controle remoto e Ombro ao vivo",
        "start_url": "/?remote=1",
        "display": "standalone",
        "background_color": "#fafafa",
        "theme_color": "#111111"
    });
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/manifest+json")],
        manifest.to_string(),
    )
}

// ---------- EQUINOX v5.0: AGORA, TERSE MODE, CONTEXT-MODE, CODEMAP, WIKI & REVIEW CARDS ----------

async fn get_agora_snapshot(State(state): State<AppState>) -> impl IntoResponse {
    if let Some(hit) = warm_cache::get("agora") {
        if hit.stale && warm_cache::try_begin_refresh("agora") {
            let db = state.db.clone();
            let cfg_lock = state.cfg.clone();
            tokio::spawn(async move {
                let (cfg, start_epoch) = {
                    let g = cfg_lock.read().await;
                    (g.clone(), EquinoxConfig::quota_cache_epoch())
                };
                if let Ok(snap) = tokio::task::spawn_blocking(move || agora::build_agora_snapshot(&db, &cfg)).await {
                    if let Ok(v) = serde_json::to_value(&snap) {
                        if EquinoxConfig::publish_if_quota_epoch(start_epoch, || {
                            warm_cache::put("agora", v, 30);
                        }) {
                            return;
                        }
                    }
                }
                warm_cache::end_refresh("agora");
            });
        }
        return (StatusCode::OK, Json(hit.value)).into_response();
    }
    warm_cache::record_miss();
    let db = state.db.clone();
    let (cfg, start_epoch) = {
        let g = state.cfg.read().await;
        (g.clone(), EquinoxConfig::quota_cache_epoch())
    };
    match tokio::task::spawn_blocking(move || agora::build_agora_snapshot(&db, &cfg)).await {
        Ok(snap) => {
            if let Ok(v) = serde_json::to_value(&snap) {
                let vc = v.clone();
                EquinoxConfig::publish_if_quota_epoch(start_epoch, || {
                    warm_cache::put("agora", vc, 30);
                });
                (StatusCode::OK, Json(v)).into_response()
            } else {
                (StatusCode::OK, Json(snap)).into_response()
            }
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn summarize_agora_gpu(State(state): State<AppState>) -> impl IntoResponse {
    let (cfg, start_epoch) = {
        let g = state.cfg.read().await;
        (g.clone(), EquinoxConfig::quota_cache_epoch())
    };
    let snap = agora::summarize_agora_with_gpu(&state.db, &cfg, &state.engine).await;
    if let Ok(v) = serde_json::to_value(&snap) {
        EquinoxConfig::publish_if_quota_epoch(start_epoch, || {
            warm_cache::put("agora", v, 30);
        });
    }
    Json(snap)
}

#[derive(Deserialize)]
struct TerseModeBody {
    mode: String,
}

async fn set_terse_mode_api(
    State(state): State<AppState>,
    Json(body): Json<TerseModeBody>,
) -> impl IntoResponse {
    match setup::set_terse_mode(&body.mode, &state.cfg, &state.db, &state.tx).await {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct ContextSearchQuery {
    blob_id: String,
    q: String,
    limit: Option<usize>,
}

async fn search_context_blob_api(
    State(state): State<AppState>,
    Query(q): Query<ContextSearchQuery>,
) -> impl IntoResponse {
    match state.db.search_context_blob(&q.blob_id, &q.q, q.limit.unwrap_or(6)) {
        Ok(hits) => (StatusCode::OK, Json(json!({ "hits": hits }))).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct RepoBody {
    repo_path: String,
    use_gpu: Option<bool>,
}

async fn build_codemap_api(Json(body): Json<RepoBody>) -> impl IntoResponse {
    let repo = body.repo_path;
    match tokio::task::spawn_blocking(move || codemap::build_code_map(&repo)).await {
        Ok(Ok(sum)) => (StatusCode::OK, Json(sum)).into_response(),
        Ok(Err(e)) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct SymbolQuery {
    repo_path: String,
    q: String,
    limit: Option<usize>,
}

async fn search_codemap_api(Query(q): Query<SymbolQuery>) -> impl IntoResponse {
    match tokio::task::spawn_blocking(move || codemap::find_symbols(&q.repo_path, &q.q, q.limit.unwrap_or(12))).await {
        Ok(Ok(hits)) => (StatusCode::OK, Json(json!({ "symbols": hits }))).into_response(),
        Ok(Err(e)) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct WikiQuery {
    repo_path: String,
}

async fn list_wiki_api(Query(q): Query<WikiQuery>) -> impl IntoResponse {
    let pages = wiki::list_wiki_pages(&q.repo_path);
    Json(json!({ "pages": pages }))
}

async fn compile_wiki_api(
    State(state): State<AppState>,
    Json(body): Json<RepoBody>,
) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    match wiki::compile_project_wiki(
        &state.db,
        &cfg,
        &state.engine,
        &state.tx,
        &body.repo_path,
        body.use_gpu.unwrap_or(true),
    )
    .await
    {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn run_auto_mem_api(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    let res = wiki::run_passive_auto_mem(&state.db, &cfg, &state.engine, &state.tx, true).await;
    Json(res)
}

#[derive(Deserialize)]
struct ReviewQuery {
    project: Option<String>,
}

async fn list_reviews_api(
    State(state): State<AppState>,
    Query(q): Query<ReviewQuery>,
) -> impl IntoResponse {
    match state.db.list_review_cards(q.project.as_deref(), 20) {
        Ok(items) => (StatusCode::OK, Json(json!({ "items": items }))).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn generate_review_api(
    State(state): State<AppState>,
    Json(req): Json<review::GenerateReviewReq>,
) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    match review::generate_review_card(&state.db, &cfg, &state.engine, &state.tx, req).await {
        Ok(card) => {
            warm_cache::evict_prefix("agora");
            (StatusCode::CREATED, Json(card)).into_response()
        }
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn generate_council_review_api(
    State(state): State<AppState>,
    Json(req): Json<review::CouncilReviewReq>,
) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    match review::generate_adversarial_council_review(&state.db, &cfg, &state.engine, &state.tx, req).await {
        Ok(res) => {
            warm_cache::evict_prefix("agora");
            (StatusCode::CREATED, Json(res)).into_response()
        }
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn approve_review_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.db.approve_review_card(&id) {
        Ok(ok) => {
            if ok {
                warm_cache::evict_prefix("agora");
                let _ = state.tx.send(json!({"type": "review_updated", "data": {"id": id, "approved": true}}).to_string());
            }
            (StatusCode::OK, Json(json!({ "ok": ok }))).into_response()
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct RequestFixBody {
    to_provider: String,
    #[serde(default)]
    note: Option<String>,
}

async fn request_fix_review_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<RequestFixBody>,
) -> impl IntoResponse {
    match review::request_fix_from_review_card(
        &state.db,
        &state.tx,
        &id,
        &body.to_provider,
        body.note.as_deref(),
    ) {
        Ok(msg) => (StatusCode::CREATED, Json(msg)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct EconomicsQuery {
    days: Option<u32>,
}

async fn get_economics_report(
    State(state): State<AppState>,
    Query(q): Query<EconomicsQuery>,
) -> impl IntoResponse {
    let days = q.days.unwrap_or(30).clamp(1, 90);
    let cache_key = format!("economics:{days}");
    if let Some(hit) = warm_cache::get(&cache_key) {
        if hit.stale && warm_cache::try_begin_refresh(&cache_key) {
            let db = state.db.clone();
            let cfg_lock = state.cfg.clone();
            let key_c = cache_key.clone();
            tokio::spawn(async move {
                let (cfg, start_epoch) = {
                    let g = cfg_lock.read().await;
                    (g.clone(), EquinoxConfig::quota_cache_epoch())
                };
                if let Ok(rep) = tokio::task::spawn_blocking(move || {
                    economics::compute_economics_report_cached_with_epoch(&db, &cfg, days, start_epoch)
                })
                .await
                {
                    if let Ok(v) = serde_json::to_value(&rep) {
                        if EquinoxConfig::publish_if_quota_epoch(start_epoch, || {
                            warm_cache::put(&key_c, v, 60);
                        }) {
                            return;
                        }
                    }
                }
                warm_cache::end_refresh(&key_c);
            });
        }
        return (StatusCode::OK, Json(hit.value)).into_response();
    }
    warm_cache::record_miss();
    let db = state.db.clone();
    let (cfg, start_epoch) = {
        let g = state.cfg.read().await;
        (g.clone(), EquinoxConfig::quota_cache_epoch())
    };
    match tokio::task::spawn_blocking(move || {
        economics::compute_economics_report_cached_with_epoch(&db, &cfg, days, start_epoch)
    })
        .await
    {
        Ok(report) => {
            if let Ok(v) = serde_json::to_value(&report) {
                let vc = v.clone();
                EquinoxConfig::publish_if_quota_epoch(start_epoch, || {
                    warm_cache::put(&cache_key, vc, 60);
                });
                (StatusCode::OK, Json(v)).into_response()
            } else {
                (StatusCode::OK, Json(report)).into_response()
            }
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct UpdateEconomicsConfigReq {
    currency: Option<String>,
    usd_to_brl: Option<f64>,
    claude_monthly_usd: Option<f64>,
    codex_monthly_usd: Option<f64>,
    gemini_monthly_usd: Option<f64>,
    electricity_kwh_usd: Option<f64>,
}

async fn update_economics_config(
    State(state): State<AppState>,
    Json(req): Json<UpdateEconomicsConfigReq>,
) -> impl IntoResponse {
    let updated = {
        // M17-06 + H18-03: Centralized interprocess reload->modify->save transaction; propagates
        // disk reload errors instead of silently overwriting with stale memory!
        let mut cfg = state.cfg.write().await;
        let saved_econ = cfg.mutate_locked(|candidate| {
            if let Some(ref cur) = req.currency {
                let norm = cur.trim().to_ascii_uppercase();
                if norm == "USD" || norm == "BRL" {
                    candidate.economics.currency = norm;
                }
            }
            if let Some(fx) = req.usd_to_brl {
                if fx.is_finite() && (1.0..=20.0).contains(&fx) {
                    candidate.economics.usd_to_brl = fx;
                }
            }
            // M15-02 + M16-02 + H17-04 + C17-CL-L03: Price-only updates compared via `config::usd_cents`
            // clear stale empirical calibration AND bump the provider revision!
            if let Some(v) = req.claude_monthly_usd {
                if v.is_finite() && (0.0..=5000.0).contains(&v) {
                    if crate::config::usd_cents(v)
                        != crate::config::usd_cents(candidate.economics.claude_monthly_usd)
                    {
                        candidate.weekly_quota.clear_reported_calibration("claude");
                    }
                    candidate.economics.claude_monthly_usd = v;
                }
            }
            if let Some(v) = req.codex_monthly_usd {
                if v.is_finite() && (0.0..=5000.0).contains(&v) {
                    if crate::config::usd_cents(v)
                        != crate::config::usd_cents(candidate.economics.codex_monthly_usd)
                    {
                        candidate.weekly_quota.clear_reported_calibration("codex");
                    }
                    candidate.economics.codex_monthly_usd = v;
                }
            }
            if let Some(v) = req.gemini_monthly_usd {
                if v.is_finite() && (0.0..=5000.0).contains(&v) {
                    if crate::config::usd_cents(v)
                        != crate::config::usd_cents(candidate.economics.gemini_monthly_usd)
                    {
                        candidate.weekly_quota.clear_reported_calibration("gemini");
                    }
                    candidate.economics.gemini_monthly_usd = v;
                }
            }
            if let Some(v) = req.electricity_kwh_usd {
                if v.is_finite() && (0.0..=5.0).contains(&v) {
                    candidate.economics.electricity_kwh_usd = v;
                }
            }
            Ok(candidate.economics.clone())
        });
        match saved_econ {
            Ok(econ) => {
                // M17-01: Invalidate caches BEFORE dropping write lock so readers never pair old config with new epoch!
                EquinoxConfig::invalidate_quota_caches();
                econ
            }
            Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    };
    let _ = state.tx.send(json!({"type": "economics_updated"}).to_string());
    (StatusCode::OK, Json(json!({ "ok": true, "economics": updated }))).into_response()
}

async fn get_adaptive_dashboard_api(State(state): State<AppState>) -> impl IntoResponse {
    if let Some(hit) = warm_cache::get("adaptive") {
        if hit.stale && warm_cache::try_begin_refresh("adaptive") {
            let db_c = state.db.clone();
            let cfg_lock = state.cfg.clone();
            tokio::spawn(async move {
                // M17-01: Capture config snapshot AND quota epoch together under the read lock!
                let (cfg, start_epoch, cache_epoch) = {
                    let g = cfg_lock.read().await;
                    (g.clone(), EquinoxConfig::quota_cache_epoch(), warm_cache::current_epoch())
                };
                if let Ok(dash) = tokio::task::spawn_blocking(move || {
                    crate::adaptive::build_adaptive_dashboard_with_epoch(&db_c, &cfg, start_epoch)
                })
                .await
                {
                    if let Ok(v) = serde_json::to_value(&dash) {
                        EquinoxConfig::publish_if_quota_epoch(start_epoch, || {
                            warm_cache::put_if_epoch("adaptive", v, 20, cache_epoch);
                        });
                    }
                }
                warm_cache::end_refresh("adaptive");
            });
        }
        return (StatusCode::OK, Json(hit.value)).into_response();
    }
    warm_cache::record_miss();
    let db = state.db.clone();
    let (cfg, start_epoch, cache_epoch) = {
        let g = state.cfg.read().await;
        (g.clone(), EquinoxConfig::quota_cache_epoch(), warm_cache::current_epoch())
    };
    match tokio::task::spawn_blocking(move || {
        crate::adaptive::build_adaptive_dashboard_with_epoch(&db, &cfg, start_epoch)
    })
    .await
    {
        Ok(dash) => {
            if let Ok(v) = serde_json::to_value(&dash) {
                let v_cache = v.clone();
                EquinoxConfig::publish_if_quota_epoch(start_epoch, || {
                    warm_cache::put_if_epoch("adaptive", v_cache, 20, cache_epoch);
                });
                (StatusCode::OK, Json(v)).into_response()
            } else {
                (StatusCode::OK, Json(dash)).into_response()
            }
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn update_adaptive_budget_api(
    State(state): State<AppState>,
    Json(req): Json<crate::adaptive::UpdateBudgetReq>,
) -> impl IntoResponse {
    let res = {
        let mut cfg = state.cfg.write().await;
        crate::adaptive::update_budget_config(&mut cfg, req)
    };
    match res {
        Ok(budget) => {
            let _ = state.tx.send(json!({"type": "adaptive_updated"}).to_string());
            (StatusCode::OK, Json(budget)).into_response()
        }
        Err(msg) => err_json(StatusCode::INTERNAL_SERVER_ERROR, msg),
    }
}

async fn update_adaptive_profile_api(
    State(state): State<AppState>,
    Json(req): Json<crate::adaptive::UpdateProfileReq>,
) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    match crate::adaptive::update_profile_action(&state.db, &cfg, req) {
        Ok(row) => {
            let _ = state.tx.send(json!({"type": "adaptive_updated"}).to_string());
            (StatusCode::OK, Json(row)).into_response()
        }
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn update_adaptive_weekly_api(
    State(state): State<AppState>,
    Json(req): Json<crate::adaptive::UpdateWeeklyQuotaReq>,
) -> impl IntoResponse {
    let res = {
        let mut cfg = state.cfg.write().await;
        crate::adaptive::update_weekly_quota_config(&mut cfg, req)
    };
    match res {
        Ok(wq) => {
            let _ = state.tx.send(json!({"type": "adaptive_updated"}).to_string());
            (StatusCode::OK, Json(wq)).into_response()
        }
        Err(msg) => err_json(StatusCode::INTERNAL_SERVER_ERROR, msg),
    }
}

async fn ask_providers_quota_api(State(state): State<AppState>) -> impl IntoResponse {
    // M15-03 + M16-01 + H16-03 + H17-04: Probe off-lock, propagate scan JoinError, and check composite provider revision under write lock!
    let cfg_snapshot = state.cfg.read().await.clone();
    let expected_codex_rev =
        crate::portfolio::capture_provider_quota_revision(&cfg_snapshot, "codex");
    let (live, pre_api_usd) = match tokio::task::spawn_blocking(move || {
        let live = crate::portfolio::read_codex_live_rate_limits();
        let pre_usd = live.as_ref().and_then(|cx| {
            let req = crate::portfolio::build_codex_live_req(cx);
            let validated = crate::portfolio::validate_quota_report(&req).ok()?;
            Some(crate::portfolio::measure_validated_quota_api_usd(&cfg_snapshot, &validated))
        });
        (live, pre_usd)
    })
    .await
    {
        Ok(pair) => pair,
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, format!("Quota telemetry task failed: {e}")),
    };
    let res = {
        let mut cfg = state.cfg.write().await;
        crate::portfolio::apply_ask_providers_for_quota(
            &state.db,
            &mut cfg,
            &state.tx,
            live,
            pre_api_usd,
            &expected_codex_rev,
        )
    };
    match res {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err(crate::portfolio::QuotaReportError::Validation(msg)) => {
            err_json(StatusCode::BAD_REQUEST, msg)
        }
        Err(crate::portfolio::QuotaReportError::Conflict(msg)) => {
            err_json(StatusCode::CONFLICT, msg)
        }
        Err(crate::portfolio::QuotaReportError::Persist(msg)) => {
            err_json(StatusCode::INTERNAL_SERVER_ERROR, msg)
        }
    }
}

async fn report_provider_quota_api(
    State(state): State<AppState>,
    Json(req): Json<crate::portfolio::ReportQuotaReq>,
) -> impl IntoResponse {
    // H15-03 + H16-03 + M16-01: Validate pure -> scan off-lock (propagate JoinError!) -> commit with revision guard!
    let validated = match crate::portfolio::validate_quota_report(&req) {
        Ok(v) => v,
        Err(crate::portfolio::QuotaReportError::Validation(msg)) => {
            return err_json(StatusCode::BAD_REQUEST, msg);
        }
        Err(crate::portfolio::QuotaReportError::Conflict(msg)) => {
            return err_json(StatusCode::CONFLICT, msg);
        }
        Err(crate::portfolio::QuotaReportError::Persist(msg)) => {
            return err_json(StatusCode::INTERNAL_SERVER_ERROR, msg);
        }
    };
    let cfg_snapshot = state.cfg.read().await.clone();
    let expected_prev_rev =
        crate::portfolio::capture_provider_quota_revision(&cfg_snapshot, &validated.provider);
    let v_for_scan = validated.clone();
    let api_usd_week = match tokio::task::spawn_blocking(move || {
        crate::portfolio::measure_validated_quota_api_usd(&cfg_snapshot, &v_for_scan)
    })
    .await
    {
        Ok(v) => v,
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, format!("Quota usage scan task failed: {e}")),
    };
    let res = {
        let mut cfg = state.cfg.write().await;
        crate::portfolio::apply_validated_quota_report(
            &mut cfg,
            validated,
            api_usd_week,
            &expected_prev_rev,
        )
    };
    match res {
        Ok(snap) => {
            let _ = state
                .tx
                .send(json!({"type": "adaptive_updated", "action": "quota_reported"}).to_string());
            (StatusCode::OK, Json(json!({ "ok": true, "snapshot": snap }))).into_response()
        }
        Err(crate::portfolio::QuotaReportError::Validation(msg)) => {
            err_json(StatusCode::BAD_REQUEST, msg)
        }
        Err(crate::portfolio::QuotaReportError::Conflict(msg)) => {
            err_json(StatusCode::CONFLICT, msg)
        }
        Err(crate::portfolio::QuotaReportError::Persist(msg)) => {
            err_json(StatusCode::INTERNAL_SERVER_ERROR, msg)
        }
    }
}

async fn get_active_economy_api(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    Json(crate::active_economy::get_status(&cfg))
}

async fn update_active_economy_config_api(
    State(state): State<AppState>,
    Json(req): Json<crate::active_economy::UpdateActiveEconomyReq>,
) -> impl IntoResponse {
    let res = {
        let mut cfg = state.cfg.write().await;
        crate::active_economy::update_config(&mut cfg, req)
    };
    match res {
        Ok(updated) => {
            let _ = state.tx.send(json!({"type": "active_economy_updated"}).to_string());
            (StatusCode::OK, Json(updated)).into_response()
        }
        Err(msg) => err_json(StatusCode::INTERNAL_SERVER_ERROR, msg),
    }
}

async fn trigger_active_economy_api(
    State(state): State<AppState>,
    body: Option<Json<crate::active_economy::TriggerActiveEconomyReq>>,
) -> impl IntoResponse {
    let run_shadow = body.map(|b| b.0.run_shadow).unwrap_or(true);
    let db = state.db.clone();
    let cfg = state.cfg.read().await.clone();
    let engine = state.engine.clone();
    let tx = state.tx.clone();
    // Run solicitation + shadow copilot asynchronously so UI responds immediately and streams via SSE
    tokio::spawn(async move {
        let _ = crate::active_economy::run_patrol_once(&db, &cfg, &engine, &tx, true, run_shadow).await;
    });
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "ok": true,
            "code": if run_shadow { "active_economy_shadow_triggered" } else { "active_economy_solicited" },
            "run_shadow": run_shadow,
            "message": if run_shadow {
                "Active Economy triggered — requesting work from active AIs and starting Shadow Copilot."
            } else {
                "Active Economy triggered — requesting work from active AIs."
            }
        })),
    )
        .into_response()
}

async fn get_system_perf() -> impl IntoResponse {
    Json(warm_cache::perf_stats())
}

async fn get_arena_overview_api(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    let ov = arena::get_arena_overview(&state.db, &cfg).await;
    Json(ov)
}

async fn upsert_arena_task_api(
    State(state): State<AppState>,
    Json(req): Json<arena::UpsertArenaTaskReq>,
) -> impl IntoResponse {
    if req.title.trim().is_empty() || req.prompt.trim().is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "Informe título e prompt da tarefa.".into());
    }
    let now = chrono::Utc::now().to_rfc3339();
    let id = req
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| format!("usr_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
    let suite = req
        .suite
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "custom".to_string());
    let curated_by = req
        .curated_by
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "user".to_string());
    let curated_low = curated_by.trim().to_ascii_lowercase();
    let local_only = suite.trim().eq_ignore_ascii_case("personal")
        || matches!(
            curated_low.as_str(),
            "repo_dna" | "replay" | "local" | "ai_codesign" | "frontier" | "claude" | "codex" | "gemini"
        )
        || !matches!(curated_low.as_str(), "builtin" | "user");
    let row = crate::db::ArenaTaskRow {
        id,
        suite,
        title: req.title.trim().to_string(),
        category: req.category.trim().to_string(),
        prompt: req.prompt.trim().to_string(),
        must_contain: req.must_contain,
        must_not_contain: req.must_not_contain,
        require_json: req.require_json,
        max_words: req.max_words,
        weight: req.weight.unwrap_or(2).clamp(1, 3),
        enabled: req.enabled.unwrap_or(true),
        is_builtin: false,
        curated_by,
        local_only,
        created_at: now.clone(),
        updated_at: now,
    };
    match state.db.upsert_arena_task_returning(&row) {
        Ok(persisted) => {
            let _ = state.tx.send(json!({"type": "arena_updated"}).to_string());
            (StatusCode::CREATED, Json(persisted)).into_response()
        }
        Err(e) => {
            let msg = e.to_string();
            let status = if msg.contains("Conflito ambíguo") || msg.contains("vazio") {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            err_json(status, msg)
        }
    }
}

async fn update_arena_task_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(mut req): Json<arena::UpsertArenaTaskReq>,
) -> impl IntoResponse {
    req.id = Some(id);
    upsert_arena_task_api(State(state), Json(req)).await.into_response()
}

async fn delete_arena_task_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.db.delete_arena_task(&id) {
        Ok(ok) => {
            let _ = state.tx.send(json!({"type": "arena_updated"}).to_string());
            (StatusCode::OK, Json(json!({ "ok": ok }))).into_response()
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn generate_personal_arena_suite_api(State(state): State<AppState>) -> impl IntoResponse {
    let db = state.db.clone();
    match tokio::task::spawn_blocking(move || arena::generate_personal_suite(&db)).await {
        Ok(Ok(tasks)) => {
            let _ = state.tx.send(json!({"type": "arena_updated"}).to_string());
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "count": tasks.len(),
                    "tasks": tasks,
                    "message": format!("{} tarefas criadas sob medida para o seu stack real!", tasks.len())
                })),
            )
                .into_response()
        }
        Ok(Err(e)) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn generate_profile_arena_suite_api(
    State(state): State<AppState>,
    Json(req): Json<arena::ProfileSuiteReq>,
) -> impl IntoResponse {
    let db = state.db.clone();
    match tokio::task::spawn_blocking(move || arena::generate_profile_suite(&db, &req)).await {
        Ok(Ok(tasks)) => {
            let _ = state.tx.send(json!({"type": "arena_updated"}).to_string());
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "count": tasks.len(),
                    "tasks": tasks,
                    "message": format!("{} tarefas geradas com o DNA do seu perfil e projeto!", tasks.len())
                })),
            )
                .into_response()
        }
        Ok(Err(e)) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn co_design_arena_api(
    State(state): State<AppState>,
    Json(req): Json<arena::CoDesignReq>,
) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    match arena::co_design_suite_with_ai(&state.db, &cfg, &state.engine, &state.tx, req).await {
        Ok((tasks, summary)) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "count": tasks.len(),
                "tasks": tasks,
                "message": summary
            })),
        )
            .into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct JudgeArenaRunReq {
    judge_provider: String,
}

async fn judge_arena_run_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<JudgeArenaRunReq>,
) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    match arena::judge_arena_run(&state.db, &cfg, &state.engine, &id, &req.judge_provider).await {
        Ok(run) => {
            warm_cache::evict_prefix("models:");
            warm_cache::evict_prefix("profile:");
            let _ = state.tx.send(json!({"type": "arena_updated", "data": {"run_id": id}}).to_string());
            (StatusCode::OK, Json(run)).into_response()
        }
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct BlindVoteReq {
    task_id: String,
    winner_model: String,
}

async fn vote_arena_blind_api(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<BlindVoteReq>,
) -> impl IntoResponse {
    if req.task_id.trim().is_empty() || req.winner_model.trim().is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "Informe task_id e winner_model.".into());
    }
    match arena::record_blind_vote(&state.db, &id, &req.task_id, &req.winner_model) {
        Ok(run) => {
            warm_cache::evict_prefix("models:");
            warm_cache::evict_prefix("profile:");
            let _ = state.tx.send(json!({"type": "arena_updated", "data": {"run_id": id}}).to_string());
            (StatusCode::OK, Json(run)).into_response()
        }
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn start_arena_run_api(
    State(state): State<AppState>,
    Json(req): Json<arena::StartArenaRunReq>,
) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    match arena::start_arena_run_with_config(state.db.clone(), cfg, state.engine.clone(), state.tx.clone(), req).await {
        Ok(progress) => (StatusCode::ACCEPTED, Json(progress)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn cancel_arena_run_api() -> impl IntoResponse {
    let cancelled = arena::request_cancel();
    Json(json!({ "ok": true, "cancelled": cancelled }))
}

async fn get_profile_advisor_api(State(state): State<AppState>) -> impl IntoResponse {
    let cache_key = "profile:advisor";
    if let Some(hit) = warm_cache::get(cache_key) {
        if hit.stale && warm_cache::try_begin_refresh(cache_key) {
            let st = state.clone();
            tokio::spawn(async move {
                let (cfg, start_epoch) = {
                    let g = st.cfg.read().await;
                    (g.clone(), warm_cache::current_epoch())
                };
                let cat = setup::recommend_catalog(&st.db, &cfg, &st.engine, "for_you", false).await;
                let hw = config::detect_hardware();
                let prof = cat
                    .profile
                    .unwrap_or_else(|| crate::profile_advisor::resolve_user_profile(&st.db, &cfg, &hw));
                let rep = crate::profile_advisor::build_profile_advisor_report(
                    prof,
                    &cat.models,
                    cat.usable_vram_gb,
                );
                if let Ok(v) = serde_json::to_value(&rep) {
                    warm_cache::put_if_epoch("profile:advisor", v, 90, start_epoch);
                } else {
                    warm_cache::end_refresh("profile:advisor");
                }
            });
        }
        return Json(hit.value);
    }
    warm_cache::record_miss();
    let (cfg, start_epoch) = {
        let g = state.cfg.read().await;
        (g.clone(), warm_cache::current_epoch())
    };
    let cat = setup::recommend_catalog(&state.db, &cfg, &state.engine, "for_you", false).await;
    let hw = config::detect_hardware();
    let prof = cat
        .profile
        .unwrap_or_else(|| crate::profile_advisor::resolve_user_profile(&state.db, &cfg, &hw));
    let rep = crate::profile_advisor::build_profile_advisor_report(
        prof,
        &cat.models,
        cat.usable_vram_gb,
    );
    let val = serde_json::to_value(&rep).unwrap_or_else(|_| json!({}));
    warm_cache::put_if_epoch(cache_key, val.clone(), 90, start_epoch);
    Json(val)
}

#[derive(Deserialize)]
struct UpdateUserProfileReq {
    role: Option<String>,
    priority: Option<String>,
    language: Option<String>,
    multitask_load: Option<String>,
    stacks: Option<Vec<String>>,
    focus_note: Option<String>,
}

async fn update_user_profile_api(
    State(state): State<AppState>,
    Json(req): Json<UpdateUserProfileReq>,
) -> impl IntoResponse {
    let updated_cfg = {
        let mut cfg = state.cfg.write().await;
        match cfg.mutate_locked(|c| {
            if let Some(r) = req.role {
                let norm = r.trim().to_ascii_lowercase();
                if matches!(
                    norm.as_str(),
                    "auto" | "fullstack" | "backend" | "gamedev" | "data_ai" | "mobile" | "product_writing"
                ) {
                    c.user_profile.role = norm;
                }
            }
            if let Some(p) = req.priority {
                let norm = p.trim().to_ascii_lowercase();
                if matches!(
                    norm.as_str(),
                    "balanced" | "speed_multitask" | "max_quality" | "long_context" | "privacy_offline"
                ) {
                    c.user_profile.priority = norm;
                }
            }
            if let Some(l) = req.language {
                let norm = l.trim().to_ascii_lowercase();
                if matches!(norm.as_str(), "pt" | "en" | "bilingual") {
                    c.user_profile.language = norm;
                }
            }
            if let Some(m) = req.multitask_load {
                let norm = m.trim().to_ascii_lowercase();
                if matches!(norm.as_str(), "auto" | "light" | "heavy") {
                    c.user_profile.multitask_load = norm;
                }
            }
            if let Some(stacks) = req.stacks {
                c.user_profile.stacks = stacks
                    .into_iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .take(8)
                    .collect();
            }
            if let Some(note) = req.focus_note {
                c.user_profile.focus_note = note.trim().chars().take(240).collect();
            }
            Ok(c.clone())
        }) {
            Ok(saved) => saved,
            Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    };

    warm_cache::evict_prefix("models:");
    warm_cache::evict_prefix("profile:");
    warm_cache::evict_prefix("agora");

    let cat = setup::recommend_catalog(&state.db, &updated_cfg, &state.engine, "for_you", false).await;
    let hw = config::detect_hardware();
    let prof = cat.profile.unwrap_or_else(|| {
        crate::profile_advisor::resolve_user_profile(&state.db, &updated_cfg, &hw)
    });
    crate::profile_advisor::sync_profile_to_shared_brain(&state.db, &prof);
    let rep = crate::profile_advisor::build_profile_advisor_report(
        prof,
        &cat.models,
        cat.usable_vram_gb,
    );
    if let Ok(v) = serde_json::to_value(&rep) {
        warm_cache::put("profile:advisor", v, 90);
    }
    let _ = state.tx.send(json!({"type": "profile_updated"}).to_string());
    (StatusCode::OK, Json(rep)).into_response()
}

#[derive(Deserialize)]
struct GuardRepoQuery {
    repo_path: String,
}

#[derive(Deserialize)]
struct GuardRepoBody {
    repo_path: String,
    #[serde(default)]
    staged_only: bool,
}

async fn get_guard_status_api(Query(q): Query<GuardRepoQuery>) -> impl IntoResponse {
    let repo = q.repo_path.trim().to_string();
    if repo.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "repo_path obrigatório".to_string());
    }
    match tokio::task::spawn_blocking(move || review::guard_hook_status(&repo)).await {
        Ok(Ok(st)) => (StatusCode::OK, Json(st)).into_response(),
        Ok(Err(e)) => {
            let msg = e.to_string();
            let lower = msg.to_ascii_lowercase();
            if lower.contains("not a git repository") || lower.contains("não é um repositório git") {
                return (
                    StatusCode::OK,
                    Json(review::GuardHookStatus {
                        installed: false,
                        hook_path: String::new(),
                        binary_path: None,
                        binary_exists: false,
                        reachable: false,
                        has_other_hooks: false,
                        repo_path: q.repo_path.trim().to_string(),
                    }),
                )
                    .into_response();
            }
            err_json(StatusCode::BAD_REQUEST, msg)
        }
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn install_guard_api(
    State(state): State<AppState>,
    Json(body): Json<GuardRepoBody>,
) -> impl IntoResponse {
    let repo = body.repo_path.trim().to_string();
    if repo.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "repo_path obrigatório".to_string());
    }
    match tokio::task::spawn_blocking(move || {
        let msg = review::install_guard_hook(&repo)?;
        let status = review::guard_hook_status(&repo)?;
        Ok::<_, anyhow::Error>((msg, status))
    })
    .await
    {
        Ok(Ok((message, status))) => {
            let _ = state
                .tx
                .send(json!({"type": "guard_updated", "data": {"installed": status.installed}}).to_string());
            (StatusCode::OK, Json(json!({ "ok": true, "message": message, "status": status })))
                .into_response()
        }
        Ok(Err(e)) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn uninstall_guard_api(
    State(state): State<AppState>,
    Json(body): Json<GuardRepoBody>,
) -> impl IntoResponse {
    let repo = body.repo_path.trim().to_string();
    if repo.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "repo_path obrigatório".to_string());
    }
    match tokio::task::spawn_blocking(move || {
        let msg = review::uninstall_guard_hook(&repo)?;
        let status = review::guard_hook_status(&repo)?;
        Ok::<_, anyhow::Error>((msg, status))
    })
    .await
    {
        Ok(Ok((message, status))) => {
            let _ = state
                .tx
                .send(json!({"type": "guard_updated", "data": {"installed": status.installed}}).to_string());
            (StatusCode::OK, Json(json!({ "ok": true, "message": message, "status": status })))
                .into_response()
        }
        Ok(Err(e)) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn scan_guard_api(Json(body): Json<GuardRepoBody>) -> impl IntoResponse {
    let repo = body.repo_path.trim().to_string();
    let staged = body.staged_only;
    if repo.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "repo_path obrigatório".to_string());
    }
    match tokio::task::spawn_blocking(move || review::run_guard_scan(&repo, staged)).await {
        Ok(Ok(report)) => (StatusCode::OK, Json(report)).into_response(),
        Ok(Err(e)) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[cfg(test)]
mod diagnostics_tests {
    use super::*;

    #[test]
    fn compute_work_order_diagnostics_and_failure_buckets() {
        let mut wo = crate::db::WorkOrder {
            id: "wo_diag_test".into(),
            title: "Test".into(),
            spec: "Spec".into(),
            repo_path: "D:/repo".into(),
            requested_by: "claude".into(),
            assigned_engine: "local".into(),
            local_model: "qwen3.5:9b".into(),
            local_model_label: None,
            escalate_to: None,
            branch_name: None,
            worktree_path: None,
            use_worktree: false,
            status: "failed".into(),
            files_hint: vec![],
            verify_cmd: None,
            verify_passed: Some(false),
            verify_output: Some("ERROR: syntax failed".into()),
            verified_patch_sha256: None,
            git_diff: None,
            diff_lines_added: 0,
            diff_lines_removed: 0,
            summary: None,
            error: Some("SLA local de 300s atingido".into()),
            failure_category: None,
            steps_taken: 2,
            max_steps: 16,
            local_tokens_in: 1200,
            local_tokens_out: 300,
            frontier_tokens_saved: 0,
            task_category: "coding".into(),
            tool_errors: 0,
            quality_score: 25,
            duration_ms: 10000,
            audit_report: None,
            created_at: String::new(),
            started_at: None,
            finished_at: None,
        };
        let steps = vec![
            crate::db::WorkOrderStep {
                id: 1,
                work_order_id: "wo_diag_test".into(),
                step_no: 1,
                actor: "local_llm".into(),
                tool_name: Some("qwen3.5:9b".into()),
                input_summary: "prompt=1200".into(),
                output_summary: "out=300".into(),
                duration_ms: 6000,
                created_at: String::new(),
            },
            crate::db::WorkOrderStep {
                id: 2,
                work_order_id: "wo_diag_test".into(),
                step_no: 1,
                actor: "tool".into(),
                tool_name: Some("read_file".into()),
                input_summary: "a.gd".into(),
                output_summary: "ok".into(),
                duration_ms: 500,
                created_at: String::new(),
            },
            crate::db::WorkOrderStep {
                id: 3,
                work_order_id: "wo_diag_test".into(),
                step_no: 2,
                actor: "verifier".into(),
                tool_name: Some("final_verify".into()),
                input_summary: "godot".into(),
                output_summary: "exit=1".into(),
                duration_ms: 1500,
                created_at: String::new(),
            },
        ];
        let diag = compute_work_order_diagnostics(&wo, &steps);
        assert_eq!(diag["phase_breakdown_ms"]["llm_ms"], 6000);
        assert_eq!(diag["phase_breakdown_ms"]["tool_ms"], 500);
        assert_eq!(diag["phase_breakdown_ms"]["verify_ms"], 1500);
        assert_eq!(diag["phase_breakdown_ms"]["unaccounted_ms"], 2000);
        assert_eq!(diag["avg_tok_per_sec"], 50.0);
        assert_eq!(diag["failure_bucket"], "sla_timeout");

        wo.error = None;
        wo.verify_passed = Some(false);
        assert_eq!(classify_failure_bucket(&wo).unwrap().0, "verify_failed");
        wo.error = Some("WDDM VRAM guard bloqueou Magnitude".into());
        assert_eq!(classify_failure_bucket(&wo).unwrap().0, "wddm_vram_guard");
    }
}
