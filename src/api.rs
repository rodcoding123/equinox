use crate::bootstrap;
use crate::brain;
use crate::config::{self, EquinoxConfig, LocalEngineConfig};
use crate::db::{Db, NewMemory};
use crate::llm::LocalEngineManager;
use crate::mcp;
use crate::providers;
use crate::router;
use crate::scheduler::{self, CreateTaskReq};
use crate::setup::{self, InstallJobState};
use crate::telemetry::{self, CaptureHandoffReq};
use crate::worker::{self, DispatchWorkOrderReq};
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, Uri, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use futures_util::stream::Stream;
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::Arc;
use tokio::sync::{RwLock, broadcast};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;
use tower_http::cors::{Any, CorsLayer};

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

pub fn build_router(state: AppState) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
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
        .route("/api/work-orders/{id}", get(get_work_order))
        .route("/api/work-orders/{id}/apply", post(apply_work_order))
        .route("/api/work-orders/{id}/escalate", post(escalate_work_order))
        .route("/api/queue/status", get(get_queue_status))
        .route("/api/queue/config", post(update_queue_config))
        // Per-Provider Telemetry & Cross-Provider Session Relay ("Passagem de Bastão")
        .route("/api/metrics/providers", get(get_provider_metrics))
        .route("/api/sessions/live", get(get_live_sessions))
        .route("/api/handoffs", get(list_handoffs))
        .route("/api/handoffs/capture", post(capture_handoff))
        .route("/api/handoffs/{id}/claim", post(claim_handoff))
        .route("/api/handoffs/{id}/complete", post(complete_handoff))
        .route("/api/handoffs/{id}", delete(delete_handoff))
        // Tiered Scheduler
        .route("/api/tasks", get(list_tasks).post(create_task))
        .route("/api/tasks/import", post(import_tasks))
        .route("/api/tasks/{id}", put(update_task).delete(delete_task))
        .route("/api/tasks/{id}/toggle", patch(toggle_task))
        .route("/api/tasks/{id}/tier", patch(update_task_tier))
        .route("/api/tasks/{id}/run", post(trigger_task_run))
        // Providers, Local Engine & 1-Click Setup
        .route("/api/setup/status", get(get_setup_status))
        .route("/api/setup/connect", post(connect_provider_oneclick))
        .route("/api/setup/protocols", post(toggle_protocols))
        .route("/api/setup/offload-mode", post(set_offload_mode))
        .route("/api/setup/hooks", post(toggle_hooks))
        .route("/api/setup/autostart", post(toggle_autostart))
        .route("/api/setup/shortcut", post(create_shortcut))
        .route("/api/setup/activate-ollama", post(activate_ollama_oneclick))
        .route("/api/setup/install-qwen4", post(install_qwen4_oneclick))
        .route("/api/setup/install-model", post(install_model_oneclick))
        .route("/api/setup/uninstall-model", post(uninstall_model_oneclick))
        .route("/api/setup/test-local", post(test_local_oneclick))
        .route("/api/models/recommend", get(recommend_models))
        .route("/api/providers", get(get_providers))
        .route("/api/providers/peer-ask", post(peer_ask))
        .route("/api/local-engine/start", post(start_local_engine))
        .route("/api/local-engine/unload", post(unload_local_engine))
        .route("/api/config/local-engine", put(update_local_engine_config))
        // Embedded Web UI
        .fallback(serve_embedded_ui)
        .layer(cors)
        .with_state(state)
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
    let cfg = state.cfg.read().await.clone();
    let mode = body.mode.as_deref().unwrap_or("auto");
    match router::hub_chat(
        &state.db,
        &cfg,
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

#[derive(Deserialize)]
struct UpdateTaskBody {
    name: String,
    schedule: String,
    notify_policy: String,
    tier: String,
    provider: String,
    escalate_provider: Option<String>,
    command: Option<String>,
    prompt: Option<String>,
    repo_path: Option<String>,
}

async fn update_task(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<UpdateTaskBody>,
) -> impl IntoResponse {
    match state.db.update_task_details(
        &id,
        &body.name,
        &body.schedule,
        &body.notify_policy,
        &body.tier,
        &body.provider,
        body.escalate_provider.as_deref(),
        body.command.as_deref(),
        body.prompt.as_deref(),
        body.repo_path.as_deref(),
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
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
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
    let cfg = state.cfg.read().await.clone();
    let hw = config::detect_hardware();
    let engine = state.engine.status(&cfg.local_engine).await;
    let provs = providers::detect_providers(&cfg).await;
    let stats = state.db.meridian_stats().ok();
    let events = state.db.list_events(25).unwrap_or_default();
    let work_orders = state.db.list_work_orders(12).unwrap_or_default();
    let tasks = state.db.list_tasks().unwrap_or_default();
    let queue = worker::queue_status(&cfg, &state.engine).await;

    Json(json!({
        "hardware": hw,
        "stats": stats,
        "engine": engine,
        "queue": queue,
        "providers": provs,
        "recent_events": events,
        "recent_work_orders": work_orders,
        "tasks": tasks,
        "server_url": cfg.base_url(),
    }))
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
        .list_session_handoffs(q.project.as_deref(), q.status.as_deref(), 25)
    {
        Ok(items) => (StatusCode::OK, Json(json!({"items": items}))).into_response(),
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
    {
        let mut cfg = state.cfg.write().await;
        if let Some(mc) = body.max_concurrent_local_jobs {
            cfg.routing.max_concurrent_local_jobs = mc.clamp(1, 3);
        }
        if let Some(mr) = body.min_free_ram_mb {
            cfg.routing.min_free_ram_mb = mr.clamp(1024, 16384);
        }
        if let Err(e) = cfg.save() {
            return err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
    }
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
    kind: Option<String>,
    limit: Option<usize>,
}

async fn list_or_search_brain(
    State(state): State<AppState>,
    Query(q): Query<BrainQuery>,
) -> impl IntoResponse {
    let limit = q.limit.unwrap_or(60).min(200);
    let res = match q.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(query) => state.db.search_memories(query, q.scope.as_deref(), limit),
        None => state
            .db
            .list_memories(q.scope.as_deref(), q.kind.as_deref(), limit),
    };
    match res {
        Ok(items) => (StatusCode::OK, Json(json!({"items": items}))).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn create_brain_memory(
    State(state): State<AppState>,
    Json(body): Json<NewMemory>,
) -> impl IntoResponse {
    match state.db.insert_memory(body) {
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

async fn list_work_orders(State(state): State<AppState>) -> impl IntoResponse {
    match state.db.list_work_orders(50) {
        Ok(items) => (StatusCode::OK, Json(json!({"items": items}))).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn get_work_order(State(state): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match state.db.get_work_order(&id) {
        Ok(Some(wo)) => {
            let steps = state.db.list_work_order_steps(&id).unwrap_or_default();
            (StatusCode::OK, Json(json!({"work_order": wo, "steps": steps}))).into_response()
        }
        Ok(None) => err_json(StatusCode::NOT_FOUND, "Work order not found".into()),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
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
    let runs = state.db.list_task_runs(None, 40).unwrap_or_default();
    Json(json!({"tasks": tasks, "runs": runs}))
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
    )
    .await
    {
        Ok(run) => (StatusCode::OK, Json(run)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn get_setup_status(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    let status = setup::get_setup_status(&cfg, &state.engine, &state.install_job).await;
    Json(status)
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
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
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
}

async fn install_model_oneclick(
    State(state): State<AppState>,
    Json(body): Json<InstallModelBody>,
) -> impl IntoResponse {
    match setup::install_or_activate_model(
        &body.model_id,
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

async fn uninstall_model_oneclick(
    State(state): State<AppState>,
    Json(body): Json<InstallModelBody>,
) -> impl IntoResponse {
    match setup::uninstall_model(
        &body.model_id,
        state.cfg.clone(),
        state.engine.clone(),
        state.db.clone(),
        state.tx.clone(),
    )
    .await
    {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(e) => err_json(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct RecommendQuery {
    use_case: Option<String>,
}

async fn recommend_models(
    State(state): State<AppState>,
    Query(q): Query<RecommendQuery>,
) -> impl IntoResponse {
    let cfg = state.cfg.read().await.clone();
    let uc = q.use_case.as_deref().unwrap_or("coding");
    let res = setup::recommend_catalog(&cfg, &state.engine, uc).await;
    Json(res)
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
        "local_engine_config": cfg.local_engine,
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
    match state.engine.start_managed(&cfg.local_engine).await {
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
    Json(new_le): Json<LocalEngineConfig>,
) -> impl IntoResponse {
    let mut cfg = state.cfg.write().await;
    cfg.local_engine = new_le;
    if let Err(e) = cfg.save() {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    let st = state.engine.status(&cfg.local_engine).await;
    (StatusCode::OK, Json(json!({"local_engine": cfg.local_engine, "status": st}))).into_response()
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
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, mime.as_ref())],
            file.data.into_owned(),
        )
            .into_response();
    }

    // SPA fallback to index.html
    if let Some(index) = WebAssets::get("index.html") {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            index.data.into_owned(),
        )
            .into_response();
    }

    (StatusCode::NOT_FOUND, "Equinox UI asset not found").into_response()
}

fn err_json(status: StatusCode, msg: String) -> Response {
    (status, Json(json!({"error": msg}))).into_response()
}
