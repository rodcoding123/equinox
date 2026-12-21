use crate::brain;
use crate::config::EquinoxConfig;
use crate::db::{Db, NewMemory};
use crate::llm::LocalEngineManager;
use crate::providers;
use crate::scheduler;
use crate::telemetry::{self, CaptureHandoffReq};
use crate::worker::{self, DispatchWorkOrderReq};
use anyhow::Result;
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::sync::Arc;
use tokio::sync::{RwLock, broadcast};

pub async fn handle_rpc(
    req: Value,
    db: &Db,
    cfg_lock: &Arc<RwLock<EquinoxConfig>>,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(json!({}));

    // Notifications (no id) require no response
    if id.is_none() && method.starts_with("notifications/") {
        return None;
    }

    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {
                "tools": { "listChanged": false }
            },
            "serverInfo": {
                "name": "equinox",
                "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": "Equinox is the user's shared cross-provider AI hub, Session Relay (Passagem de Bastão), and single-flight local GPU Harness² worker. 1) Call equinox_get_context first to inherit shared context, pending handoffs, and active parallel sessions across Claude/Codex/Gemini. 2) Use equinox_compress_context (local GPU) for large logs/files and equinox_run_filtered for noisy git/test CLI output. 3) Use equinox_offload_task(wait=true) for ONE atomic micro-slice at a time (1-2 files, <=450 lines: unit tests, i18n, mocks, helpers). NEVER stack 2+ local jobs or create sleep/timer polling loops — if local GPU is busy or fails, finish directly in frontier or delegate via target_engine='codex'/'gemini'."
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": mcp_tool_definitions() })),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            dispatch_tool_call(name, args, db, cfg_lock, engine, tx).await
        }
        other => Err((-32601, format!("Method not found: {other}"))),
    };

    let resp_id = id.unwrap_or(Value::Null);
    match result {
        Ok(res) => Some(json!({
            "jsonrpc": "2.0",
            "id": resp_id,
            "result": res
        })),
        Err((code, message)) => Some(json!({
            "jsonrpc": "2.0",
            "id": resp_id,
            "error": {
                "code": code,
                "message": message
            }
        })),
    }
}

async fn dispatch_tool_call(
    name: &str,
    args: Value,
    db: &Db,
    cfg_lock: &Arc<RwLock<EquinoxConfig>>,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
) -> std::result::Result<Value, (i32, String)> {
    // H19-02: Capture config snapshot AND quota epoch atomically under the same read lock!
    let (cfg, start_epoch) = {
        let g = cfg_lock.read().await;
        (g.clone(), EquinoxConfig::quota_cache_epoch())
    };

    match name {
        "equinox_get_context" => {
            let scope = args.get("scope").and_then(|v| v.as_str());
            let caller = args
                .get("caller_provider")
                .and_then(|v| v.as_str())
                .unwrap_or("frontier");
            let max_chars = args
                .get("max_chars")
                .and_then(|v| v.as_u64())
                .unwrap_or(4000) as usize;
            let digest = brain::build_compact_digest(db, scope, caller, max_chars)
                .map_err(|e| (-32000, e.to_string()))?;
            let mut markdown = digest.markdown.clone();
            // Inject live Local GPU Offload directive directly into every frontier session's
            // Turn-1 context so Claude/Codex/Gemini always offload automatically without user nudging.
            if caller != "local" {
                let has_local = cfg
                    .local_engine
                    .model_path
                    .as_deref()
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false)
                    || !cfg.local_engine.endpoint.trim().is_empty();
                if has_local {
                    // M-07: Display the effective coder model matching the coder-based adaptive allowances!
                    let coder_name = cfg.local_engine.coder_model_name();
                    let model_label = if coder_name.is_empty() {
                        "local GPU model".to_string()
                    } else {
                        coder_name.to_string()
                    };
                    let is_maximum = cfg.routing.offload_mode == "maximum";
                    let adaptive_directive = crate::adaptive::build_provider_directive(db, &cfg, caller);
                    let directive = format!(
                        "\n\n## Equinox Hub ({model_label} · {mode_tag})\n\
                        - {adaptive_directive}\n\
                        - Atomic slices (<=2 files): `equinox_offload_task(target_engine=\"local\", wait=true)` ($0). Logs/diffs: `equinox_compress_context` / `equinox_run_filtered`.\n\
                        - Peer check before major merges: `equinox_adversarial_review(repo_path, author_provider=\"{caller}\")`.",
                        mode_tag = if is_maximum { "hybrid-max" } else { "balanced" }
                    );
                    markdown.push_str(&directive);
                }
                let parallel = telemetry::build_parallel_awareness_markdown(db, &digest.scope, caller);
                if !parallel.is_empty() {
                    markdown.push_str(&parallel);
                }
            }
            // Enforce caller's max_chars budget strictly on the FINAL response (zero post-budget bloat)
            if markdown.chars().count() > max_chars {
                markdown = markdown.chars().take(max_chars.saturating_sub(24)).collect::<String>();
                markdown.push_str("\n…[trimmed to budget]");
            }
            let _ = db.log_event(
                "mcp_call",
                caller,
                &format!("Context digest requested (scope: {})", digest.scope),
                &format!("Delivered ~{} tokens ({} memories)", digest.approx_tokens, digest.included_memories),
                0,
                1500,
            );
            let _ = tx.send(json!({"type": "event_logged", "data": {"kind": "mcp_call"}}).to_string());
            Ok(tool_text_ok(&markdown))
        }
        "equinox_memory_search" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let scope = args.get("scope").and_then(|v| v.as_str());
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(8) as usize;
            let hits = db
                .search_memories(query, scope, limit)
                .map_err(|e| (-32000, e.to_string()))?;
            let text = serde_json::to_string_pretty(&hits).unwrap_or_else(|_| "[]".into());
            Ok(tool_text_ok(&text))
        }
        "equinox_memory_save" => {
            let kind = args
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("handoff")
                .to_string();
            let scope = args
                .get("scope")
                .and_then(|v| v.as_str())
                .unwrap_or("global")
                .to_string();
            let title = args
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("Untitled memory")
                .to_string();
            let content = args
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let source_provider = args
                .get("source_provider")
                .and_then(|v| v.as_str())
                .unwrap_or("frontier")
                .to_string();
            let tags = args
                .get("tags")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let pinned = args.get("pinned").and_then(|v| v.as_bool()).unwrap_or(false);

            let saved = db
                .insert_memory(NewMemory {
                    kind,
                    scope: scope.clone(),
                    title: title.clone(),
                    content,
                    source_provider: source_provider.clone(),
                    tags,
                    pinned,
                })
                .map_err(|e| (-32000, e.to_string()))?;

            let _ = db.log_event(
                "memory",
                &source_provider,
                &format!("Saved memory [{scope}]: {title}"),
                &saved.id,
                0,
                0,
            );
            let _ = tx.send(json!({"type": "memory_updated", "data": {"id": saved.id}}).to_string());
            Ok(tool_text_ok(&serde_json::to_string_pretty(&saved).unwrap()))
        }
        "equinox_offload_task" => {
            let files_hint: Vec<String> = args
                .get("files_hint")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let spec = args
                .get("spec")
                .and_then(|v| v.as_str())
                .ok_or((-32602, "Missing required argument `spec`".to_string()))?
                .to_string();
            let title = crate::worker::derive_work_order_title(
                args.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                &files_hint,
                &spec,
            );
            let req = DispatchWorkOrderReq {
                title,
                spec,
                repo_path: args
                    .get("repo_path")
                    .and_then(|v| v.as_str())
                    .ok_or((-32602, "Missing required argument `repo_path`".to_string()))?
                    .to_string(),
                files_hint,
                verify_cmd: args
                    .get("verify_cmd")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                use_worktree: args.get("use_worktree").and_then(|v| v.as_bool()),
                requested_by: args
                    .get("requested_by")
                    .and_then(|v| v.as_str())
                    .unwrap_or("frontier_mcp")
                    .to_string(),
                max_steps: args.get("max_steps").and_then(|v| v.as_i64()),
                escalate_to: args
                    .get("escalate_to")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                target_engine: args
                    .get("target_engine")
                    .and_then(|v| v.as_str())
                    .map(String::from),
            };
            let wait = args.get("wait").and_then(|v| v.as_bool()).unwrap_or(true);
            let wait_timeout_secs = args
                .get("wait_timeout_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(85)
                .clamp(5, 160);
            let is_local_target = req
                .target_engine
                .as_deref()
                .map(|s| s.trim().eq_ignore_ascii_case("local") || s.trim().is_empty())
                .unwrap_or(true);
            if is_local_target {
                if let Some(reject_reason) = worker::preflight_local_dispatch_for_provider(
                    db,
                    &cfg,
                    &req.requested_by,
                    &req.repo_path,
                    &req.spec,
                    &req.files_hint,
                    wait,
                ) {
                    return Ok(tool_text_ok(&format!(
                        "Work Order NOT queued (instant pre-flight reject).\n- Reason: {reject_reason}\n- Action: Edit directly in frontier right now OR re-dispatch with `target_engine=\"codex\"`/`\"gemini\"`. Do NOT poll or schedule timers."
                    )));
                }
            }
            let wo = worker::create_work_order(db, &cfg, req)
                .map_err(|e| (-32000, e.to_string()))?;

            let db_c = db.clone();
            let eng_c = engine.clone();
            let tx_c = tx.clone();
            let id_c = wo.id.clone();
            let handle = tokio::spawn(async move {
                worker::execute_work_order(db_c, cfg, eng_c, tx_c, id_c).await
            });

            if wait {
                // Bounded wait so MCP clients never hit hard RPC timeouts on cold GPU loads or multi-step runs
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait_timeout_secs);
                while !handle.is_finished() && std::time::Instant::now() < deadline {
                    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                }
                if handle.is_finished() {
                    let completed = handle
                        .await
                        .map_err(|e| (-32000, e.to_string()))?
                        .map_err(|e| (-32000, e.to_string()))?;

                    let report = format_completed_work_order_report(&completed);
                    Ok(tool_text_ok(&report))
                } else {
                    let cur = db.get_work_order(&wo.id).ok().flatten();
                    let qpos = worker::queue_position(&wo.id)
                        .map(|p| format!(", queue_pos=#{p}"))
                        .unwrap_or_default();
                    let step_info = cur
                        .map(|w| format!("status={}, steps={}/{}{qpos}", w.status, w.steps_taken, w.max_steps))
                        .unwrap_or_else(|| format!("status=running{qpos}"));
                    Ok(tool_text_ok(&format!(
                        "Work Order `{}` is still running/queued locally ({step_info}) after {wait_timeout_secs}s. Call `equinox_work_order_status(work_order_id=\"{}\", wait_secs=35)` once to wait cleanly for its final summary and unified diff without multiple polling turns.",
                        wo.id, wo.id
                    )))
                }
            } else {
                let qpos = worker::queue_position(&wo.id)
                    .map(|p| format!(" (position #{p} in local queue)"))
                    .unwrap_or_default();
                Ok(tool_text_ok(&format!(
                    "Started Work Order `{}` on local GPU{qpos} (150s hard SLA). Do NOT stack another local job and NEVER create timers/sleeps to poll — call `equinox_work_order_status(work_order_id=\"{}\", wait_secs=45)` AT MOST ONCE when ready for the diff.",
                    wo.id, wo.id
                )))
            }
        }
        "equinox_work_order_status" => {
            let id = args
                .get("work_order_id")
                .and_then(|v| v.as_str())
                .ok_or((-32602, "Missing `work_order_id`".to_string()))?;
            let wait_secs = args
                .get("wait_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(45)
                .min(60);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait_secs);
            let wo = loop {
                let mut cur = db
                    .get_work_order(id)
                    .map_err(|e| (-32000, e.to_string()))?
                    .ok_or((-32000, format!("Work order `{id}` not found")))?;
                worker::fail_if_stale_orphan(db, &mut cur);
                if (cur.status != "queued" && cur.status != "running")
                    || std::time::Instant::now() >= deadline
                {
                    break cur;
                }
                tokio::time::sleep(std::time::Duration::from_millis(600)).await;
            };
            let steps = db
                .list_work_order_steps(id)
                .map_err(|e| (-32000, e.to_string()))?;
            let guidance = if wo.status == "queued" || wo.status == "running" {
                "Still running under 150s hard SLA cap. Call equinox_work_order_status(wait_secs=45) AT MOST ONCE more — NEVER set sleep/timers or polling loops; if it fails or exceeds SLA, finish directly in frontier."
            } else if wo.status == "failed" {
                "Work Order failed — do NOT retry the same spec on local GPU; finish directly in frontier or split/delegate via target_engine='codex'/'gemini'."
            } else {
                "Completed."
            };
            Ok(tool_text_ok(
                &serde_json::to_string_pretty(&json!({"work_order": wo, "steps": steps, "guidance": guidance})).unwrap(),
            ))
        }
        "equinox_apply_work_order" => {
            let id = args
                .get("work_order_id")
                .and_then(|v| v.as_str())
                .ok_or((-32602, "Missing `work_order_id`".to_string()))?;
            let existing = db
                .get_work_order(id)
                .map_err(|e| (-32000, e.to_string()))?
                .ok_or((-32000, format!("Work order `{id}` not found")))?;
            if existing.worktree_path.is_none() {
                if existing.status == "applied" {
                    return Ok(tool_text_ok(&format!(
                        "Work Order `{id}` was already applied to `{}` (status: applied). No further apply step is required.",
                        existing.repo_path
                    )));
                }
                if existing.status == "failed" {
                    return Err((
                        -32000,
                        format!(
                            "Work Order `{id}` failed ({}) — cannot apply failed work order.",
                            worker::authoritative_work_order_outcome(&existing)
                        ),
                    ));
                }
                if matches!(
                    existing.status.as_str(),
                    "queued" | "running" | "applying" | "applying_pre" | "applying_post"
                ) {
                    return Err((
                        -32000,
                        format!(
                            "Work Order `{id}` is still in progress (status: {}) — wait for completion before applying.",
                            existing.status
                        ),
                    ));
                }
                // Codex R45 P2 #7: NEVER misclassify an isolated scratch worktree whose directory
                // disappeared (`use_worktree == true` + `worktree_path == None`) as in-place!
                if existing.use_worktree {
                    return Err((
                        -32000,
                        format!(
                            "Work Order `{id}` ran in an isolated worktree (`use_worktree=true`), but its worktree path is no longer available on disk (status: {}). Cannot apply missing isolated worktree.",
                            existing.status
                        ),
                    ));
                }
                if existing.status == "succeeded" {
                    return Ok(tool_text_ok(&format!(
                        "Work Order `{id}` already executed in-place inside `{}` (status: succeeded, outcome: {}). Its edits are already on disk — no separate apply step is required.",
                        existing.repo_path,
                        worker::authoritative_work_order_outcome(&existing)
                    )));
                }
                return Err((
                    -32000,
                    format!(
                        "Work Order `{id}` has no worktree to apply (status: {}).",
                        existing.status
                    ),
                ));
            }
            let report = worker::apply_worktree_to_repo_detailed(db, id)
                .map_err(|e| (-32000, e.to_string()))?;
            let applied = report.work_order;
            let _ = tx.send(
                json!({"type": "work_order_updated", "data": {"id": applied.id, "status": applied.status}})
                    .to_string(),
            );
            let msg = match report.cleanup {
                worker::WorktreeCleanupOutcome::Cleaned => format!(
                    "Applied Work Order `{}` cleanly to `{}` and removed its temporary worktree and administrative directory.",
                    applied.id, applied.repo_path
                ),
                worker::WorktreeCleanupOutcome::PreservedAt { path, reason } => format!(
                    "Applied Work Order `{}` cleanly to `{}`. Its worktree/branch was preserved intact at `{}` ({reason}).",
                    applied.id,
                    applied.repo_path,
                    path.display()
                ),
                worker::WorktreeCleanupOutcome::Incomplete {
                    remaining_worktree,
                    remaining_admin_dir,
                    remaining_branch,
                    reason,
                } => {
                    let mut leftovers: Vec<String> = Vec::new();
                    if let Some(wt) = remaining_worktree {
                        leftovers.push(format!("worktree=`{}`", wt.display()));
                    }
                    if let Some(adm) = remaining_admin_dir {
                        leftovers.push(format!("admin_dir=`{}`", adm.display()));
                    }
                    if let Some(br) = remaining_branch {
                        leftovers.push(format!("branch=`{br}`"));
                    }
                    format!(
                        "Applied Work Order `{}` cleanly to `{}`, but cleanup was incomplete ({reason}). Remaining artifact(s): {}.",
                        applied.id,
                        applied.repo_path,
                        if leftovers.is_empty() {
                            "none".to_string()
                        } else {
                            leftovers.join(", ")
                        }
                    )
                }
            };
            Ok(tool_text_ok(&msg))
        }
        "equinox_ask_peer" => {
            let target = args
                .get("target_provider")
                .and_then(|v| v.as_str())
                .unwrap_or("local");
            let caller = args
                .get("caller_provider")
                .and_then(|v| v.as_str())
                .unwrap_or("frontier");
            let prompt = args
                .get("prompt")
                .and_then(|v| v.as_str())
                .ok_or((-32602, "Missing `prompt`".to_string()))?;
            let scope = args.get("scope").and_then(|v| v.as_str());
            let cwd = args.get("cwd").and_then(|v| v.as_str());
            let (answer, _, _) =
                providers::ask_peer(db, &cfg, engine, target, caller, prompt, scope, cwd)
                    .await
                    .map_err(|e| (-32000, e.to_string()))?;
            Ok(tool_text_ok(&answer))
        }
        "equinox_list_tasks" => {
            let tasks = db.list_tasks().map_err(|e| (-32000, e.to_string()))?;
            Ok(tool_text_ok(&serde_json::to_string_pretty(&tasks).unwrap()))
        }
        "equinox_trigger_task" => {
            let task_id = args
                .get("task_id")
                .and_then(|v| v.as_str())
                .ok_or((-32602, "Missing `task_id`".to_string()))?
                .to_string();
            let run = scheduler::run_task(db.clone(), cfg, engine.clone(), tx.clone(), task_id, true)
                .await
                .map_err(|e| (-32000, e.to_string()))?;
            Ok(tool_text_ok(&serde_json::to_string_pretty(&run).unwrap()))
        }
        "equinox_handoff_session" => {
            let req = CaptureHandoffReq {
                live_session_id: args.get("live_session_id").and_then(|v| v.as_str()).map(String::from),
                source_provider: args.get("source_provider").and_then(|v| v.as_str()).map(String::from),
                source_session_id: args.get("source_session_id").and_then(|v| v.as_str()).map(String::from),
                target_provider: args.get("target_provider").and_then(|v| v.as_str()).map(String::from),
                project: args.get("project").and_then(|v| v.as_str()).map(String::from),
                repo_path: args.get("repo_path").and_then(|v| v.as_str()).map(String::from),
                title: args.get("title").and_then(|v| v.as_str()).map(String::from),
                objective: args.get("objective").and_then(|v| v.as_str()).map(String::from),
                completed_summary: args.get("completed_summary").and_then(|v| v.as_str()).map(String::from),
                pending_next_steps: args.get("pending_next_steps").and_then(|v| v.as_str()).map(String::from),
                touched_files: args
                    .get("touched_files")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                    .unwrap_or_default(),
                auto_wip_commit: args.get("auto_wip_commit").and_then(|v| v.as_bool()).unwrap_or(false),
            };
            let saved = telemetry::capture_session_handoff(db, tx, req)
                .map_err(|e| (-32000, e.to_string()))?;
            Ok(tool_text_ok(&format!(
                "Session Handoff `{}` created ({} → {} | project `{}` | branch `{}`).\n\nOne-line resume trigger for the next AI:\n`Retome o handoff {} do Equinox usando equinox_resume_handoff(handoff_id=\"{}\") e continue exatamente de onde parou.`\n\n{}",
                saved.id,
                saved.source_provider,
                saved.target_provider,
                saved.project,
                saved.git_branch.as_deref().unwrap_or("-"),
                saved.id,
                saved.id,
                saved.resume_prompt
            )))
        }
        "equinox_resume_handoff" => {
            let handoff_id = args.get("handoff_id").and_then(|v| v.as_str());
            let project = args.get("project").and_then(|v| v.as_str());
            let caller = args
                .get("caller_provider")
                .and_then(|v| v.as_str())
                .unwrap_or("frontier");
            let (_, md) = telemetry::resume_handoff_markdown(db, tx, handoff_id, project, caller)
                .map_err(|e| (-32000, e.to_string()))?;
            Ok(tool_text_ok(&md))
        }
        "equinox_compress_context" => {
            let req = worker::CompressContextReq {
                question: args
                    .get("question")
                    .and_then(|v| v.as_str())
                    .ok_or((-32602, "Missing required argument `question`".to_string()))?
                    .to_string(),
                repo_path: args
                    .get("repo_path")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                paths: args
                    .get("paths")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                    .unwrap_or_default(),
                raw_text: args
                    .get("raw_text")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                caller_provider: args
                    .get("caller_provider")
                    .and_then(|v| v.as_str())
                    .unwrap_or("frontier_mcp")
                    .to_string(),
            };
            let res = worker::compress_context(db, &cfg, engine, tx, req)
                .await
                .map_err(|e| (-32000, e.to_string()))?;
            Ok(tool_text_ok(&format!(
                "### Compressed Dossier (via free local GPU `{}` in {:.1}s · ~{} paid tokens saved)\n\n{}",
                res.model,
                res.duration_ms as f64 / 1000.0,
                res.frontier_tokens_saved,
                res.summary
            )))
        }
        "equinox_run_filtered" => {
            let command = args
                .get("command")
                .and_then(|v| v.as_str())
                .ok_or((-32602, "Missing required argument `command`".to_string()))?;
            let cwd = args.get("cwd").and_then(|v| v.as_str());
            let provider = args
                .get("caller_provider")
                .and_then(|v| v.as_str())
                .unwrap_or("frontier_mcp");
            let db_c = db.clone();
            let cmd_s = command.to_string();
            let cwd_s = cwd.map(String::from);
            let prov_s = provider.to_string();
            let exec = tokio::task::spawn_blocking(move || {
                crate::filter::run_filtered_command(&cmd_s, cwd_s.as_deref(), &prov_s, Some(&db_c))
            })
            .await
            .map_err(|e| (-32000, e.to_string()))?
            .map_err(|e| (-32000, e.to_string()))?;
            Ok(tool_text_ok(&format!(
                "[equinox-filter: exit={} · -{}% ({} tokens saved)]\n{}",
                exec.exit_code,
                exec.result.reduction_pct,
                exec.result.tokens_saved,
                exec.result.filtered_output
            )))
        }
        "equinox_mcp_search" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let server = args.get("server").and_then(|v| v.as_str());
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(15).clamp(1, 50) as usize;
            let tools = db
                .search_mcp_gateway_tools(query, server, limit)
                .map_err(|e| (-32000, e.to_string()))?;
            let compact: Vec<Value> = tools
                .into_iter()
                .map(|t| {
                    json!({
                        "server": t.server_name,
                        "tool": t.tool_name,
                        "description": t.description
                    })
                })
                .collect();
            Ok(tool_text_ok(&serde_json::to_string_pretty(&compact).unwrap()))
        }
        "equinox_mcp_schema" => {
            let server = args
                .get("server")
                .and_then(|v| v.as_str())
                .ok_or((-32602, "Missing `server`".to_string()))?;
            let tool = args
                .get("tool")
                .and_then(|v| v.as_str())
                .ok_or((-32602, "Missing `tool`".to_string()))?;
            let row = db
                .get_mcp_gateway_tool(server, tool)
                .map_err(|e| (-32000, e.to_string()))?
                .ok_or((-32000, format!("Tool `{server}.{tool}` not indexed in Meta-MCP Gateway")))?;
            Ok(tool_text_ok(&format!(
                "Server: `{}`\nTool: `{}`\nDescription: {}\nInputSchema:\n{}",
                row.server_name, row.tool_name, row.description, row.input_schema_json
            )))
        }
        "equinox_mcp_call" => {
            let server = args
                .get("server")
                .and_then(|v| v.as_str())
                .ok_or((-32602, "Missing `server`".to_string()))?;
            let tool = args
                .get("tool")
                .and_then(|v| v.as_str())
                .ok_or((-32602, "Missing `tool`".to_string()))?;
            let call_args = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let res = crate::mcp_gateway::call_gateway_tool(db, server, tool, call_args)
                .await
                .map_err(|e| (-32000, e.to_string()))?;
            Ok(tool_text_ok(&serde_json::to_string_pretty(&res).unwrap()))
        }
        "equinox_lease_files" => {
            let req = crate::orchestrator::AcquireLeaseReq {
                repo_path: args
                    .get("repo_path")
                    .and_then(|v| v.as_str())
                    .ok_or((-32602, "Missing `repo_path`".to_string()))?
                    .to_string(),
                files: args
                    .get("files")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                    .unwrap_or_default(),
                literal_files: args
                    .get("literal_files")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                    .unwrap_or_default(),
                holder_provider: args
                    .get("holder_provider")
                    .and_then(|v| v.as_str())
                    .unwrap_or("frontier")
                    .to_string(),
                holder_session: args.get("holder_session").and_then(|v| v.as_str()).map(String::from),
                reason: args.get("reason").and_then(|v| v.as_str()).map(String::from),
                ttl_mins: args.get("ttl_mins").and_then(|v| v.as_i64()),
            };
            let res = crate::orchestrator::acquire_file_leases(db, tx, req)
                .map_err(|e| (-32000, e.to_string()))?;
            Ok(tool_text_ok(&serde_json::to_string_pretty(&res).unwrap()))
        }
        "equinox_release_lease" => {
            let id = args
                .get("lease_id")
                .and_then(|v| v.as_str())
                .ok_or((-32602, "Missing `lease_id`".to_string()))?;
            let ok = db.delete_file_lease(id).map_err(|e| (-32000, e.to_string()))?;
            Ok(tool_text_ok(&json!({"released": ok, "lease_id": id}).to_string()))
        }
        "equinox_agent_send" => {
            let req = crate::orchestrator::SendAgentMsgReq {
                from_provider: args
                    .get("from_provider")
                    .and_then(|v| v.as_str())
                    .unwrap_or("frontier")
                    .to_string(),
                to_provider: args
                    .get("to_provider")
                    .and_then(|v| v.as_str())
                    .unwrap_or("all")
                    .to_string(),
                project: args.get("project").and_then(|v| v.as_str()).map(String::from),
                subject: args
                    .get("subject")
                    .and_then(|v| v.as_str())
                    .ok_or((-32602, "Missing `subject`".to_string()))?
                    .to_string(),
                body: args
                    .get("body")
                    .and_then(|v| v.as_str())
                    .ok_or((-32602, "Missing `body`".to_string()))?
                    .to_string(),
                thread_id: args.get("thread_id").and_then(|v| v.as_str()).map(String::from),
                kind: args
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .map(crate::db::AgentMessageKind::parse),
                session_outcome: match args.get("session_outcome").and_then(|v| v.as_str()) {
                    Some(raw) => Some(crate::db::AgentMessageOutcome::parse(raw).ok_or((
                        -32602,
                        format!(
                            "Invalid `session_outcome` `{raw}` (expected progress|blocked|succeeded|failed)"
                        ),
                    ))?),
                    None => None,
                },
                session_claim_token: args
                    .get("session_claim_token")
                    .and_then(|v| v.as_str())
                    .map(String::from),
            };
            let saved = crate::orchestrator::send_agent_message(db, tx, req)
                .map_err(|e| (-32000, e.to_string()))?;
            Ok(tool_text_ok(&serde_json::to_string_pretty(&saved).unwrap()))
        }
        "equinox_agent_inbox" => {
            let provider = args.get("provider").and_then(|v| v.as_str());
            let unread_only = args.get("unread_only").and_then(|v| v.as_bool()).unwrap_or(true);
            let mark_read = args.get("mark_read").and_then(|v| v.as_bool()).unwrap_or(false);
            let session_claim_token = args.get("session_claim_token").and_then(|v| v.as_str());
            // H43-04 + L43-02: Single `BEGIN IMMEDIATE` transaction combines inbox snapshot and
            // generation-checked conditional `mark_read` so concurrent `/rearm` CANNOT interleave,
            // AND explicitly reports marked vs protected-skipped message IDs when `mark_read=true`!
            let outcome = db
                .read_agent_inbox_atomic(provider, unread_only, 20, mark_read, session_claim_token)
                .map_err(|e| (-32000, e.to_string()))?;
            if mark_read {
                crate::master_relay::sync_urgent_inbox_disk_cache(db);
                let payload = json!({
                    "messages": outcome.messages,
                    "marked_read_ids": outcome.marked_read_ids,
                    "protected_skipped": outcome
                        .protected_conflicts
                        .into_iter()
                        .map(|(id, reason)| json!({ "id": id, "reason": reason }))
                        .collect::<Vec<_>>(),
                });
                Ok(tool_text_ok(&serde_json::to_string_pretty(&payload).unwrap()))
            } else {
                Ok(tool_text_ok(&serde_json::to_string_pretty(&outcome.messages).unwrap()))
            }
        }
        "equinox_search_output" => {
            let blob_id = args
                .get("blob_id")
                .and_then(|v| v.as_str())
                .ok_or((-32602, "Missing `blob_id`".to_string()))?;
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(5) as usize;
            let hits = db
                .search_context_blob(blob_id, query, limit)
                .map_err(|e| (-32000, e.to_string()))?;
            Ok(tool_text_ok(&serde_json::to_string_pretty(&hits).unwrap()))
        }
        "equinox_find_symbol" => {
            let repo_path = args
                .get("repo_path")
                .and_then(|v| v.as_str())
                .ok_or((-32602, "Missing `repo_path`".to_string()))?;
            let query = args
                .get("query")
                .and_then(|v| v.as_str())
                .ok_or((-32602, "Missing `query`".to_string()))?;
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
            let hits = crate::codemap::find_symbols(repo_path, query, limit)
                .map_err(|e| (-32000, e.to_string()))?;
            Ok(tool_text_ok(&serde_json::to_string_pretty(&hits).unwrap()))
        }
        "equinox_review_diff" => {
            let repo_path = args
                .get("repo_path")
                .and_then(|v| v.as_str())
                .ok_or((-32602, "Missing `repo_path`".to_string()))?
                .to_string();
            let card = crate::review::generate_review_card(
                db,
                &cfg,
                engine,
                tx,
                crate::review::GenerateReviewReq {
                    repo_path,
                    project: args.get("project").and_then(|v| v.as_str()).map(String::from),
                    work_order_id: args.get("work_order_id").and_then(|v| v.as_str()).map(String::from),
                    reviewer_engine: args.get("reviewer_engine").and_then(|v| v.as_str()).map(String::from),
                    local_only: args
                        .get("local_only")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                },
            )
            .await
            .map_err(|e| (-32000, e.to_string()))?;
            Ok(tool_text_ok(&serde_json::to_string_pretty(&card).unwrap()))
        }
        "equinox_adversarial_review" => {
            let repo_path = args
                .get("repo_path")
                .and_then(|v| v.as_str())
                .ok_or((-32602, "Missing `repo_path`".to_string()))?
                .to_string();
            let reviewers = args
                .get("reviewers")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let result = crate::review::generate_adversarial_council_review(
                db,
                &cfg,
                engine,
                tx,
                crate::review::CouncilReviewReq {
                    repo_path,
                    project: args.get("project").and_then(|v| v.as_str()).map(String::from),
                    author_provider: args
                        .get("author_provider")
                        .and_then(|v| v.as_str())
                        .map(String::from),
                    work_order_id: args
                        .get("work_order_id")
                        .and_then(|v| v.as_str())
                        .map(String::from),
                    reviewers,
                    notify_author: args
                        .get("notify_author")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true),
                    local_only: args
                        .get("local_only")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                },
            )
            .await
            .map_err(|e| (-32000, e.to_string()))?;
            crate::warm_cache::evict_prefix("agora");
            Ok(tool_text_ok(&serde_json::to_string_pretty(&result).unwrap()))
        }
        "equinox_arena_curate" => {
            let curated_by = args
                .get("curated_by")
                .and_then(|v| v.as_str())
                .unwrap_or("frontier")
                .to_string();
            let replace_personal = args
                .get("replace_personal")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let raw_tasks = args
                .get("tasks")
                .ok_or((-32602, "Missing required array `tasks`".to_string()))?;
            let incoming: Vec<crate::arena::UpsertArenaTaskReq> =
                serde_json::from_value(raw_tasks.clone())
                    .map_err(|e| (-32602, format!("Invalid `tasks` array: {e}")))?;
            let saved = crate::arena::curate_tasks_from_frontier(
                db,
                tx,
                &curated_by,
                replace_personal,
                incoming,
            )
            .map_err(|e| (-32000, e.to_string()))?;
            let summary_lines: Vec<String> = saved
                .iter()
                .map(|t| format!("- `{}` [{}] {} (suite={}, peso={})", t.id, t.category, t.title, t.suite, t.weight))
                .collect();
            Ok(tool_text_ok(&format!(
                "Arena Local curada com sucesso por `{curated_by}` ({} tarefas salvas na suite personalizada):\n{}\n\nPróximo passo opcional: chame `equinox_arena_run(suite=\"personal\", wait=true)` para rodar o duelo ao vivo na GPU local do usuário e comparar os modelos instalados.",
                saved.len(),
                summary_lines.join("\n")
            )))
        }
        "equinox_arena_run" => {
            let suite = args
                .get("suite")
                .and_then(|v| v.as_str())
                .map(String::from)
                .or_else(|| Some("personal".to_string()));
            let models: Vec<String> = args
                .get("models")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let task_ids: Vec<String> = args
                .get("task_ids")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let skip_tested = args
                .get("skip_tested")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let wait = args.get("wait").and_then(|v| v.as_bool()).unwrap_or(true);
            let wait_timeout_secs = args
                .get("wait_timeout_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(115)
                .clamp(10, 180);

            // C11-H01: MCP `equinox_arena_run` documents `models` strictly as local Ollama models —
            // convert them into explicit typed `kind: "local"` targets so a transient Ollama inventory
            // failure can NEVER silently route a namespaced local tag (e.g. `codex/gpt-5:high`) to cloud!
            let typed_targets: Vec<crate::arena::ArenaTargetSpec> = models
                .into_iter()
                .map(|m| crate::arena::ArenaTargetSpec {
                    kind: "local".to_string(),
                    model: m,
                    endpoint: None,
                })
                .collect();

            let cfg_snap = cfg_lock.read().await.clone();
            let progress = crate::arena::start_arena_run_with_config(
                db.clone(),
                cfg_snap,
                engine.clone(),
                tx.clone(),
                crate::arena::StartArenaRunReq {
                    suite: suite.clone(),
                    models: Vec::new(),
                    targets: typed_targets,
                    ollama_endpoint: None,
                    task_ids,
                    skip_tested,
                    allow_external_personal_tasks: false,
                },
            )
            .await
            .map_err(|e| (-32000, e.to_string()))?;

            let run_id = progress.run_id.clone().unwrap_or_default();
            if !wait {
                return Ok(tool_text_ok(&format!(
                    "Arena `{run_id}` iniciada na GPU local ({} etapas na suite `{}`). Acompanhe no painel Equinox → GPU Local → Arena.",
                    progress.total_steps,
                    progress.suite
                )));
            }

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait_timeout_secs);
            while std::time::Instant::now() < deadline {
                let p = crate::arena::get_progress();
                if !p.running || p.run_id.as_deref() != Some(run_id.as_str()) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(700)).await;
            }

            if let Ok(Some(raw)) = db.get_arena_run(&run_id) {
                if let Ok(run) = serde_json::from_str::<crate::arena::ArenaRunResult>(&raw) {
                    let mut md = format!(
                        "## Arena Local Concluída (`{}` — {})\n- **Resumo:** {}\n- **Vencedor:** `{}` · **Duração:** {:.1}s · **Tarefas:** {}\n\n| # | Modelo | Nota Geral | Qualidade | Velocidade | Checks |\n|---|--------|------------|-----------|------------|--------|\n",
                        run.id,
                        run.suite_label_pt,
                        run.summary_pt,
                        run.winner_model.as_deref().unwrap_or("—"),
                        run.duration_secs,
                        run.tasks_count
                    );
                    for mr in &run.results {
                        md.push_str(&format!(
                            "| #{} | `{}` | **{:.1}/100** | {:.0}/100 | {:.1} tok/s ({:.1}s) | {}/{} ({:.0}%) |\n",
                            mr.rank,
                            mr.model,
                            mr.overall_score,
                            mr.quality_avg,
                            mr.speed_avg_tps,
                            mr.avg_latency_secs,
                            mr.checks_passed,
                            mr.checks_total,
                            mr.pass_rate_pct
                        ));
                    }
                    md.push_str("\n### Prévia das respostas por tarefa\n");
                    for mr in &run.results {
                        md.push_str(&format!("\n**`{}`**:\n", mr.model));
                        for t in &mr.tasks {
                            let prev: String = t.output_preview.chars().take(220).collect();
                            md.push_str(&format!(
                                "- [{}] {}/{} checks ({:.1} tok/s): {}\n",
                                t.task_title, t.passed_checks, t.total_checks, t.tokens_per_sec, prev.replace('\n', " ")
                            ));
                        }
                    }
                    return Ok(tool_text_ok(&md));
                }
            }

            let latest_p = crate::arena::get_progress();
            Ok(tool_text_ok(&format!(
                "Arena `{run_id}` ainda em execução ({}% — {}). Acompanhe ao vivo no Dashboard do Equinox (`GPU Local → Arena`).",
                latest_p.percent, latest_p.status_pt
            )))
        }
        "equinox_profile_recommend" => {
            // M19-02: Parse individual optional request fields and merge ONLY provided fields onto
            // the freshly reloaded on-disk config inside `mutate_locked` so concurrent field edits
            // (e.g. `language` vs `role` across processes) NEVER clobber each other!
            let role_opt = args
                .get("role")
                .and_then(|v| v.as_str())
                .map(|r| r.trim().to_ascii_lowercase())
                .filter(|norm| {
                    matches!(
                        norm.as_str(),
                        "auto" | "fullstack" | "backend" | "gamedev" | "data_ai" | "mobile" | "product_writing"
                    )
                });
            let priority_opt = args
                .get("priority")
                .and_then(|v| v.as_str())
                .map(|p| p.trim().to_ascii_lowercase())
                .filter(|norm| {
                    matches!(
                        norm.as_str(),
                        "balanced" | "speed_multitask" | "max_quality" | "long_context" | "privacy_offline"
                    )
                });
            let lang_opt = args
                .get("language")
                .and_then(|v| v.as_str())
                .map(|l| l.trim().to_ascii_lowercase())
                .filter(|norm| matches!(norm.as_str(), "pt" | "en" | "bilingual"));
            let multi_opt = args
                .get("multitask_load")
                .and_then(|v| v.as_str())
                .map(|m| m.trim().to_ascii_lowercase())
                .filter(|norm| matches!(norm.as_str(), "auto" | "light" | "heavy"));
            let stacks_opt: Option<Vec<String>> = args.get("stacks").and_then(|v| v.as_array()).map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                    .filter(|s| !s.is_empty())
                    .take(8)
                    .collect()
            });
            let note_opt: Option<String> = args
                .get("focus_note")
                .and_then(|v| v.as_str())
                .map(|note| note.trim().chars().take(240).collect());

            let changed = role_opt.is_some()
                || priority_opt.is_some()
                || lang_opt.is_some()
                || multi_opt.is_some()
                || stacks_opt.is_some()
                || note_opt.is_some();

            let active_cfg = if changed {
                let mut w = cfg_lock.write().await;
                let saved = w
                    .mutate_locked(|c| {
                        if let Some(r) = role_opt {
                            c.user_profile.role = r;
                        }
                        if let Some(p) = priority_opt {
                            c.user_profile.priority = p;
                        }
                        if let Some(l) = lang_opt {
                            c.user_profile.language = l;
                        }
                        if let Some(m) = multi_opt {
                            c.user_profile.multitask_load = m;
                        }
                        if let Some(st) = stacks_opt {
                            c.user_profile.stacks = st;
                        }
                        if let Some(note) = note_opt {
                            c.user_profile.focus_note = note;
                        }
                        Ok(c.clone())
                    })
                    .map_err(|e| (-32000, format!("Failed saving user profile config: {e}")))?;
                crate::warm_cache::evict_prefix("models:");
                crate::warm_cache::evict_prefix("profile:");
                crate::warm_cache::evict_prefix("agora");
                let _ = tx.send(json!({"type": "profile_updated"}).to_string());
                saved
            } else {
                cfg.clone()
            };

            let hw = crate::config::detect_hardware();
            // F-M06: Query configured Ollama native base directly without CLI gating!
            let ollama_base = crate::setup::resolve_configured_ollama_native_base(&active_cfg.local_engine);
            let ollama_models = crate::setup::detect_ollama_models_at(&ollama_base).await;
            let eng_st = engine.status(&active_cfg.local_engine).await;
            let mut cat = crate::catalog::recommend_for_hardware(
                &hw,
                "for_you",
                &ollama_models,
                &eng_st.active_model,
                crate::setup::has_qwen4_fable_files(),
            );
            let prof = crate::profile_advisor::resolve_user_profile_inner(db, &active_cfg, &hw, false);
            if changed {
                crate::profile_advisor::sync_profile_to_shared_brain(db, &prof);
            }
            crate::profile_advisor::apply_profile_to_models(&mut cat.models, &prof, "for_you");
            let report = crate::profile_advisor::build_profile_advisor_report(
                prof,
                &cat.models,
                cat.usable_vram_gb,
            );

            let mut md = format!(
                "## Perfil Vivo & Recomendações Equinox\n- **Resumo:** {} (confiança {}%)\n- **Hardware:** {}\n- **Headline:** {}\n- **Dica:** {}\n\n### Top 5 Modelos Locais para o seu Perfil\n| # | Modelo | Match | VRAM | Encaixe | Motivo |\n|---|--------|-------|------|---------|--------|\n",
                report.profile.signals_summary_pt,
                report.profile.confidence_pct,
                cat.hardware_tier_label,
                report.headline_pt,
                report.next_tip_pt
            );
            for (idx, m) in cat.models.iter().take(5).enumerate() {
                md.push_str(&format!(
                    "| #{} | `{}` ({}) | **{}%** | {:.1} GB | {} | {} |\n",
                    idx + 1,
                    m.id,
                    m.name,
                    m.profile_match,
                    m.size_gb,
                    m.fit_label,
                    m.why_for_you_pt
                ));
            }
            if let Some(ref duo) = report.local_duo {
                md.push_str(&format!(
                    "\n### Dupla Local Recomendada\n- **Dia a dia (0 spill):** `{}` ({}% match)\n",
                    duo.daily_driver.id, duo.daily_driver.profile_match
                ));
                if let Some(ref hh) = duo.heavy_hitter {
                    md.push_str(&format!(
                        "- **Especialista pesado:** `{}` ({}% match)\n",
                        hh.id, hh.profile_match
                    ));
                }
            }
            md.push_str("\n### Qual IA usar para quê (Seu Squad)\n| Cenário | Melhor IA | Alternativa | Custo / Quota |\n|---------|-----------|-------------|---------------|\n");
            for sc in &report.squad {
                md.push_str(&format!(
                    "| {} | **{}** | {} | {} |\n",
                    sc.task_pt, sc.best_label, sc.fallback_label, sc.cost_hint
                ));
            }
            Ok(tool_text_ok(&md))
        }
        "equinox_adaptive_status" => {
            let caller = args
                .get("caller_provider")
                .and_then(|v| v.as_str())
                .unwrap_or("gemini");
            let dash = crate::adaptive::build_adaptive_dashboard_with_epoch(db, &cfg, start_epoch);
            let directive = crate::adaptive::build_provider_directive(db, &cfg, caller);
            let mut md = format!(
                "## Equinox Economia Adaptativa & Relay Semanal\n- **Diretiva para `{caller}`:** {directive}\n- **Envelope de Recursos:** {} (RAM livre {:.1} GB / piso {:.1} GB · CPU {}% / teto {}% · GPU ociosa disponível: {}%)\n- **Coordenação Semanal:** {}\n\n### Cotas Semanais (Resets Escalonados)\n| Provedor | Plano | Reset | Usado Semanal | Status | Ação |\n|----------|-------|-------|---------------|--------|------|\n",
                dash.envelope.summary_pt,
                dash.envelope.ram_free_gb,
                dash.budget.min_free_ram_gb,
                dash.envelope.cpu_load_pct,
                dash.budget.max_cpu_pct,
                dash.envelope.gpu_idle_opportunity_pct,
                dash.weekly_coordinator.coordinator_headline_pt
            );
            for wp in &dash.weekly_coordinator.providers {
                md.push_str(&format!(
                    "| {} | US${:.0}/mês | {} ({}) | {}% | **{}** | {} |\n",
                    wp.label,
                    wp.monthly_plan_usd,
                    wp.reset_day_label_pt,
                    wp.reset_countdown_pt,
                    wp.weekly_used_pct,
                    wp.status_label_pt,
                    wp.recommended_action_pt
                ));
            }
            md.push_str("\n### Autonomia Atual por Provedor (Modelo Ativo)\n| Provedor | Nível | Status | 1ª Passagem | Retrabalho | ROI Líquido Médio |\n|----------|-------|--------|-------------|------------|-------------------|\n");
            for p in dash.profiles.iter().filter(|x| x.is_active_model) {
                md.push_str(&format!(
                    "| {} | **L{}** ({}) | {} | {}% | {}% | US${:.3}/task |\n",
                    p.provider_label,
                    p.effective_level,
                    p.level_spec.name_pt,
                    p.status_badge,
                    p.first_pass_rate_pct,
                    p.rework_rate_pct,
                    p.avg_net_roi_usd
                ));
            }
            Ok(tool_text_ok(&md))
        }
        "equinox_report_quota" => {
            let provider = args
                .get("provider")
                .and_then(|v| v.as_str())
                .ok_or((-32602, "Missing `provider` (claude|codex|gemini)".to_string()))?;
            let weekly_used_pct = args.get("weekly_used_pct").and_then(|v| v.as_f64()).map(|v| v as f32);
            let remaining_pct = args.get("remaining_pct").and_then(|v| v.as_f64()).map(|v| v as f32);
            if weekly_used_pct.is_none() && remaining_pct.is_none() {
                return Err((-32602, "Missing `weekly_used_pct` or `remaining_pct` (0..100)".to_string()));
            }
            // M15-06: Checked conversion for `reset_weekday` — reject 256 / negative / non-integer cleanly!
            let reset_weekday = match args.get("reset_weekday") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    let raw = v.as_u64().ok_or((
                        -32602,
                        "`reset_weekday` must be an integer 0..=6 (Mon..Sun)".to_string(),
                    ))?;
                    let wd = u8::try_from(raw).map_err(|_| {
                        (
                            -32602,
                            "`reset_weekday` must be an integer 0..=6 (Mon..Sun)".to_string(),
                        )
                    })?;
                    Some(wd)
                }
            };
            let req = crate::portfolio::ReportQuotaReq {
                provider: provider.to_string(),
                weekly_used_pct,
                remaining_pct,
                reset_at: args.get("reset_at").and_then(|v| v.as_str()).map(String::from),
                reset_in_hours: args.get("reset_in_hours").and_then(|v| v.as_f64()),
                reset_weekday,
                plan_tier: args.get("plan_tier").and_then(|v| v.as_str()).map(String::from),
                monthly_usd: args.get("monthly_usd").and_then(|v| v.as_f64()),
                source: Some("mcp_report".to_string()),
                note: args.get("note").and_then(|v| v.as_str()).map(String::from),
            };
            // M15-03 + M15-06 + H16-03 + M16-01: Validate off-lock, scan off-lock (propagate JoinError!), commit with revision guard!
            let validated = crate::portfolio::validate_quota_report(&req).map_err(|e| match e {
                crate::portfolio::QuotaReportError::Validation(m) => (-32602, m),
                crate::portfolio::QuotaReportError::Conflict(m) => (-32001, m),
                crate::portfolio::QuotaReportError::Persist(m) => (-32000, m),
            })?;
            let cfg_snap = cfg_lock.read().await.clone();
            let expected_prev_rev =
                crate::portfolio::capture_provider_quota_revision(&cfg_snap, &validated.provider);
            let v_scan = validated.clone();
            let api_usd_week = tokio::task::spawn_blocking(move || {
                crate::portfolio::measure_validated_quota_api_usd(&cfg_snap, &v_scan)
            })
            .await
            .map_err(|e| (-32000, format!("Quota usage scan task failed: {e}")))?;
            let snap = {
                let mut w = cfg_lock.write().await;
                crate::portfolio::apply_validated_quota_report(
                    &mut w,
                    validated,
                    api_usd_week,
                    &expected_prev_rev,
                )
                .map_err(|e| match e {
                    crate::portfolio::QuotaReportError::Validation(m) => (-32602, m),
                    crate::portfolio::QuotaReportError::Conflict(m) => (-32001, m),
                    crate::portfolio::QuotaReportError::Persist(m) => (-32000, m),
                })?
            };
            let _ = tx.send(json!({"type": "adaptive_updated", "action": "mcp_quota_report"}).to_string());
            Ok(tool_text_ok(&format!(
                "Cota real de `{provider}` registrada via MCP: **{:.0}%** usada (reset: {}, capacidade semanal calibrada: {}). O Relay Semanal e o Otimizador de Planos já foram atualizados.",
                snap.used_pct,
                snap.reset_at_iso.as_deref().unwrap_or("dia configurado"),
                snap.calibrated_weekly_api_usd
                    .map(|v| format!("~US$ {v:.0}/sem"))
                    .unwrap_or_else(|| "calibrando".to_string())
            )))
        }
        "equinox_spawn_session" => {
            let req = crate::master_relay::SpawnSessionReq {
                target_provider: args
                    .get("target_provider")
                    .and_then(|v| v.as_str())
                    .ok_or((-32602, "Missing `target_provider` (claude|codex|gemini|local)".to_string()))?
                    .to_string(),
                requested_by: args
                    .get("requested_by")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("dashboard")
                    .to_string(),
                model: args.get("model").and_then(|v| v.as_str()).map(String::from),
                repo_path: args
                    .get("repo_path")
                    .and_then(|v| v.as_str())
                    .ok_or((-32602, "Missing `repo_path`".to_string()))?
                    .to_string(),
                project: args.get("project").and_then(|v| v.as_str()).map(String::from),
                title: args
                    .get("title")
                    .and_then(|v| v.as_str())
                    .ok_or((-32602, "Missing `title`".to_string()))?
                    .to_string(),
                prompt: args
                    .get("prompt")
                    .and_then(|v| v.as_str())
                    .ok_or((-32602, "Missing `prompt`".to_string()))?
                    .to_string(),
                keep_listening: args.get("keep_listening").and_then(|v| v.as_bool()).unwrap_or(false),
                allow_parallel: args.get("allow_parallel").and_then(|v| v.as_bool()).unwrap_or(false),
            };
            let sess = crate::master_relay::spawn_provider_session(
                db.clone(),
                cfg,
                engine.clone(),
                tx.clone(),
                req,
            )
            .await
            .map_err(|e| (-32000, e.to_string()))?;
            Ok(tool_text_ok(&format!(
                "Sessão Master `{}` despachada para **{}** (modo: `{}`, status: **{}**, projeto: `{}`).\n- Resumo: {}\n- Acompanhe via `equinox_session_status(session_id=\"{}\")` ou na aba Fluxo do Dashboard.",
                sess.id,
                sess.target_provider,
                sess.mode,
                sess.status,
                sess.project,
                sess.output_summary.as_deref().unwrap_or("Iniciada."),
                sess.id
            )))
        }
        "equinox_session_status" => {
            if let Some(sid) = args.get("session_id").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) {
                let sess = db
                    .get_spawned_session(sid)
                    .map_err(|e| (-32000, e.to_string()))?
                    .ok_or((-32000, format!("Sessão `{sid}` não encontrada.")))?;
                Ok(tool_text_ok(&serde_json::to_string_pretty(&sess).unwrap()))
            } else {
                let st = crate::master_relay::get_status(db, &cfg);
                Ok(tool_text_ok(&serde_json::to_string_pretty(&st).unwrap()))
            }
        }
        other => Err((-32601, format!("Unknown tool: {other}"))),
    }
}

fn tool_text_ok(text: &str) -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": text
        }],
        "isError": false
    })
}

fn mcp_tool_definitions() -> Value {
    json!([
        {
            "name": "equinox_get_context",
            "description": "Retrieve a compact shared-brain context digest (user profile, active project decisions, and recent cross-provider handoffs from Claude, Codex, Gemini, and Local workers).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "scope": { "type": "string", "description": "Project slug or 'global'" },
                    "caller_provider": { "type": "string", "description": "claude | codex | gemini | local" },
                    "max_chars": { "type": "integer", "description": "Max digest characters (default 4000)" }
                }
            }
        },
        {
            "name": "equinox_memory_search",
            "description": "Full-text search (FTS5) across the Equinox shared memory bank spanning all connected AI providers.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "scope": { "type": "string" },
                    "limit": { "type": "integer" }
                },
                "required": ["query"]
            }
        },
        {
            "name": "equinox_memory_save",
            "description": "Persist a durable user preference, architectural decision, project fact, or cross-provider handoff note into Equinox Shared Brain.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["user_profile", "project", "decision", "preference", "handoff", "timeline"] },
                    "scope": { "type": "string" },
                    "title": { "type": "string" },
                    "content": { "type": "string" },
                    "source_provider": { "type": "string" },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "pinned": { "type": "boolean" }
                },
                "required": ["kind", "scope", "title", "content"]
            }
        },
        {
            "name": "equinox_offload_task",
            "description": "Harness² Offload: dispatch ONE atomic micro-slice (1-2 files, <=450 lines, <=2800 char spec: unit tests, i18n, mocks, helpers) to the free local GPU ($0), OR delegate heavy multi-file coding via target_engine='codex'/'gemini'/'claude'. Default wait=true waits up to 85s and returns the full diff in ONE call (zero polling). Hard local SLA is 150s and queue cap is 2 jobs — NEVER stack 3+ local jobs or use sleep/timers to poll; if local fails/busy, finish directly in frontier.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": { "type": "string" },
                    "spec": { "type": "string", "description": "Detailed step-by-step specification (<=2800 chars for local) with exact file paths, line ranges, and acceptance criteria" },
                    "repo_path": { "type": "string", "description": "Absolute path to target repository, linked worktree, or subdirectory (e.g. repo/web)" },
                    "files_hint": { "type": "array", "items": { "type": "string" } },
                    "verify_cmd": { "type": "string", "description": "Test/lint/build command to validate edits" },
                    "use_worktree": { "type": "boolean", "description": "Optional. Omit for smart auto-mode (in-place inside linked feature worktrees; isolated worktree on main repos)." },
                    "requested_by": { "type": "string", "description": "Calling provider (claude | codex | gemini)" },
                    "target_engine": { "type": "string", "enum": ["local", "codex", "gemini", "claude"], "description": "Execution engine: 'local' (default, free local GPU for atomic 1-2 file slices) or 'codex'/'gemini'/'claude' (delegate heavy coding to a sibling paid CLI)" },
                    "max_steps": { "type": "integer" },
                    "wait": { "type": "boolean", "description": "Wait synchronously up to wait_timeout_secs and return the full diff in one call (default true — strongly recommended; avoid wait=false polling loops)" },
                    "wait_timeout_secs": { "type": "integer", "description": "Max seconds to wait synchronously (default 85, max 160)" }
                },
                "required": ["title", "spec", "repo_path"]
            }
        },
        {
            "name": "equinox_work_order_status",
            "description": "Long-poll status, step trace, verification output, and unified diff of an Equinox Work Order. Defaults to wait_secs=35 (max 60) so you finish in ONE call without timers or repeated polling.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "work_order_id": { "type": "string" },
                    "wait_secs": { "type": "integer", "description": "Seconds (0-60) to wait for queued/running Work Order to finish before returning (default 35)" }
                },
                "required": ["work_order_id"]
            }
        },
        {
            "name": "equinox_apply_work_order",
            "description": "Apply the reviewed git diff of an isolated Equinox Work Order cleanly onto the target repository and delete its temporary worktree/branch in one call.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "work_order_id": { "type": "string" }
                },
                "required": ["work_order_id"]
            }
        },
        {
            "name": "equinox_ask_peer",
            "description": "Ask a sibling AI provider (local | claude | codex | gemini) a targeted question or review request with Equinox shared context automatically attached.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target_provider": { "type": "string", "enum": ["local", "claude", "codex", "gemini"] },
                    "caller_provider": { "type": "string" },
                    "prompt": { "type": "string" },
                    "scope": { "type": "string" },
                    "cwd": { "type": "string" }
                },
                "required": ["target_provider", "prompt"]
            }
        },
        {
            "name": "equinox_list_tasks",
            "description": "List unified scheduled automation tasks managed by Equinox across Tier 0/1/2/3.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "equinox_trigger_task",
            "description": "Run a scheduled automation task immediately via Equinox's tiered router.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string" }
                },
                "required": ["task_id"]
            }
        },
        {
            "name": "equinox_handoff_session",
            "description": "Create a seamless Cross-Provider Session Handoff (Passagem de Bastão) capturing live git branch/HEAD/dirty files/diff-stat, completed work, and exact next steps so Claude, Codex, Gemini, or Local AI can resume without losing context or repeating work.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string" },
                    "repo_path": { "type": "string", "description": "Absolute path to repo or active worktree" },
                    "source_provider": { "type": "string", "description": "claude | codex | gemini | local" },
                    "target_provider": { "type": "string", "description": "any | claude | codex | gemini | local" },
                    "title": { "type": "string" },
                    "objective": { "type": "string" },
                    "completed_summary": { "type": "string" },
                    "pending_next_steps": { "type": "string" },
                    "touched_files": { "type": "array", "items": { "type": "string" } },
                    "auto_wip_commit": { "type": "boolean", "description": "Optional: create a safe WIP git commit before handing off (default false)" }
                },
                "required": ["repo_path", "title"]
            }
        },
        {
            "name": "equinox_resume_handoff",
            "description": "Claim and resume a pending Equinox Session Handoff by handoff_id (or latest pending handoff for a project). Returns exact repo/worktree path, git state, completed work, next steps, and active parallel sessions to avoid file collisions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "handoff_id": { "type": "string", "description": "Optional specific hnd_xxx id; if omitted, claims latest pending handoff for `project`" },
                    "project": { "type": "string" },
                    "caller_provider": { "type": "string", "description": "claude | codex | gemini | local" }
                }
            }
        },
        {
            "name": "equinox_compress_context",
            "description": "Free Local GPU Context Compressor: read large files, build/test logs, or diffs locally on the GPU and return a surgical 300-600 token dossier with exact line numbers and root causes — saving 5k-30k paid frontier tokens per call.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "question": { "type": "string", "description": "Specific question or facts you need extracted" },
                    "repo_path": { "type": "string", "description": "Optional base directory for relative `paths`" },
                    "paths": { "type": "array", "items": { "type": "string" }, "description": "Up to 6 file paths to inspect locally" },
                    "raw_text": { "type": "string", "description": "Optional raw log, error dump, or git diff to compress" },
                    "caller_provider": { "type": "string", "description": "claude | codex | gemini" }
                },
                "required": ["question"]
            }
        },
        {
            "name": "equinox_run_filtered",
            "description": "RTK-style deterministic CLI token killer (<5ms, 0 GPU): runs git/vitest/cargo/build commands and strips noisy passing lines/progress bars while preserving 100% of errors and stack traces — saving 60%-90% output tokens.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "cwd": { "type": "string" },
                    "caller_provider": { "type": "string" }
                },
                "required": ["command"]
            }
        },
        {
            "name": "equinox_mcp_search",
            "description": "Meta-MCP Gateway (Lazy Tool Loading): search indexed backend MCP tools across all absorbed servers without paying Turn-0 schema bloat.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "server": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }
        },
        {
            "name": "equinox_mcp_schema",
            "description": "Meta-MCP Gateway: fetch the exact JSON inputSchema for one specific backend tool on demand.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "server": { "type": "string" },
                    "tool": { "type": "string" }
                },
                "required": ["server", "tool"]
            }
        },
        {
            "name": "equinox_mcp_call",
            "description": "Meta-MCP Gateway: execute any absorbed backend MCP tool on demand.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "server": { "type": "string" },
                    "tool": { "type": "string" },
                    "arguments": { "type": "object" }
                },
                "required": ["server", "tool"]
            }
        },
        {
            "name": "equinox_lease_files",
            "description": "MCP Agent Mail advisory file leases: reserve files/globs before editing in parallel repos so sibling AIs (Claude/Codex/Gemini) see active leases and avoid overwrites.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo_path": { "type": "string" },
                    "files": { "type": "array", "items": { "type": "string" } },
                    "holder_provider": { "type": "string" },
                    "holder_session": { "type": "string" },
                    "reason": { "type": "string" },
                    "ttl_mins": { "type": "integer" }
                },
                "required": ["repo_path", "files", "holder_provider"]
            }
        },
        {
            "name": "equinox_release_lease",
            "description": "Release an active Equinox advisory file lease by lease_id.",
            "inputSchema": {
                "type": "object",
                "properties": { "lease_id": { "type": "string" } },
                "required": ["lease_id"]
            }
        },
        {
            "name": "equinox_agent_send",
            "description": "Send an asynchronous structured message to a sibling AI provider (claude | codex | gemini | local | all) in Equinox Agent Inbox.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "from_provider": { "type": "string" },
                    "to_provider": { "type": "string" },
                    "project": { "type": "string" },
                    "subject": { "type": "string" },
                    "body": { "type": "string" },
                    "thread_id": { "type": "string" },
                    "kind": {
                        "type": "string",
                        "enum": ["note", "coordination", "handoff"],
                        "description": "Structured message kind: use 'coordination' or 'handoff' (with exact checkout repo_path in `project`) to declare active cross-AI coordination; defaults to 'note'."
                    },
                    "session_outcome": {
                        "type": "string",
                        "enum": ["progress", "blocked", "succeeded", "failed"],
                        "description": "Explicit structured lifecycle outcome for relay sessions: use 'progress' or 'blocked' for intermediate updates (keeps reservation active), and 'succeeded' or 'failed' ONLY when the session reaches its terminal outcome."
                    },
                    "session_claim_token": {
                        "type": "string",
                        "description": "Relay collector ownership token (`clm_...`) required when completing a claimed `antigravity_queue` session via terminal `session_outcome` (`succeeded` | `failed`)."
                    }
                },
                "required": ["from_provider", "to_provider", "subject", "body"]
            }
        },
        {
            "name": "equinox_agent_inbox",
            "description": "Read unread/recent asynchronous messages left by sibling AI providers (Claude, Codex, Gemini) in Equinox Agent Inbox. Response shape: when `mark_read` is false (default), returns a JSON array of message snapshots (each including `delivery_generation`); when `mark_read` is true, atomically marks eligible messages read in one transaction and returns `{ \"messages\": [...], \"marked_read_ids\": [...], \"protected_skipped\": [{ \"id\", \"reason\" }] }`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "provider": { "type": "string" },
                    "unread_only": { "type": "boolean" },
                    "mark_read": { "type": "boolean" },
                    "session_claim_token": {
                        "type": "string",
                        "description": "Optional relay collector ownership token (`clm_...`) required to mark a protected `antigravity_queue` delivery read."
                    }
                }
            }
        },
        {
            "name": "equinox_search_output",
            "description": "Context-Mode SQLite FTS5 search: query specific relevant lines inside a large sandboxed tool output (blob_id returned by equinox_mcp_call) to cut context bloat by 95-99%.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "blob_id": { "type": "string" },
                    "query": { "type": "string" },
                    "limit": { "type": "integer" }
                },
                "required": ["blob_id", "query"]
            }
        },
        {
            "name": "equinox_find_symbol",
            "description": "Serena-style fast symbol & route lookup (<150ms, 0 GPU): returns exact file:line, signature, and 4-line context so you read ONLY the exact lines needed instead of entire files.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo_path": { "type": "string" },
                    "query": { "type": "string" },
                    "limit": { "type": "integer" }
                },
                "required": ["repo_path", "query"]
            }
        },
        {
            "name": "equinox_review_diff",
            "description": "Driver-Reviewer Executive Card: have the free local GPU or an isolated read-only sibling AI (codex/claude) produce a 3-bullet human summary + risk verdict for uncommitted changes or a Work Order.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo_path": { "type": "string" },
                    "project": { "type": "string" },
                    "work_order_id": { "type": "string" },
                    "reviewer_engine": { "type": "string", "enum": ["local", "codex", "claude"] },
                    "local_only": { "type": "boolean", "description": "Keep review strictly on loopback local GPU ($0)" }
                },
                "required": ["repo_path"]
            }
        },
        {
            "name": "equinox_adversarial_review",
            "description": "Proactive Cross-Provider Adversarial Council: dispatches the redacted diff in strict isolated READ-ONLY mode to 2 independent peer providers (excluding author_provider), flags disagreements/blockers, and proactively notifies the author in Equinox Inbox.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo_path": { "type": "string" },
                    "project": { "type": "string" },
                    "author_provider": { "type": "string", "enum": ["claude", "codex", "gemini"] },
                    "work_order_id": { "type": "string" },
                    "reviewers": { "type": "array", "items": { "type": "string", "enum": ["claude", "codex", "local"] } },
                    "notify_author": { "type": "boolean" },
                    "local_only": { "type": "boolean", "description": "Keep review strictly on local GPU ($0); never send diff to external peer CLIs" }
                },
                "required": ["repo_path"]
            }
        },
        {
            "name": "equinox_arena_curate",
            "description": "Co-create a hyper-personalized Local GPU Benchmark Arena suite directly from your current conversation knowledge about the user's real stack, repo, style, and recent tasks. Saves up to 8 verifiable benchmark tasks into Equinox Arena (suite='personal').",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "curated_by": { "type": "string", "description": "Your provider name: claude | codex | gemini | antigravity" },
                    "replace_personal": { "type": "boolean", "description": "Replace previous 'personal' suite tasks (default true)" },
                    "tasks": {
                        "type": "array",
                        "description": "Up to 8 concise, realistic local-model benchmark tasks",
                        "items": {
                            "type": "object",
                            "properties": {
                                "title": { "type": "string" },
                                "category": { "type": "string", "enum": ["coding", "json", "debug", "refactor", "writing", "review"] },
                                "prompt": { "type": "string", "description": "Self-contained prompt executable in 1-shot by a local GPU model" },
                                "must_contain": { "type": "array", "items": { "type": "string" } },
                                "must_not_contain": { "type": "array", "items": { "type": "string" } },
                                "require_json": { "type": "boolean" },
                                "max_words": { "type": "integer" },
                                "weight": { "type": "integer", "description": "1..3" },
                                "suite": { "type": "string", "description": "Default 'personal'" }
                            },
                            "required": ["title", "category", "prompt"]
                        }
                    }
                },
                "required": ["tasks"]
            }
        },
        {
            "name": "equinox_arena_run",
            "description": "Run the Equinox Local GPU Benchmark Arena comparing installed Ollama models head-to-head on a suite (e.g. 'personal', 'codigo_tools', 'raciocinio_pt', 'custom') and return the ranked scorecard (quality, tok/s, checks, previews).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "suite": { "type": "string", "description": "Suite id (default 'personal')" },
                    "models": { "type": "array", "items": { "type": "string" }, "description": "Optional subset of installed Ollama models; defaults to all installed chat models" },
                    "task_ids": { "type": "array", "items": { "type": "string" } },
                    "skip_tested": { "type": "boolean", "description": "Skip models already tested on this exact suite and merge their results into the podium (default true)" },
                    "wait": { "type": "boolean", "description": "Wait synchronously for the scorecard (default true)" },
                    "wait_timeout_secs": { "type": "integer", "description": "Bounded wait cap in seconds (default 115, max 180)" }
                }
            }
        },
        {
            "name": "equinox_profile_recommend",
            "description": "Inspect (or update) the user's Live Profile and return personalized Local GPU Model recommendations (ranked by Profile Match % with Arena evidence + 2-model duo) and the custom 'Which AI to use for what' Squad routing matrix across Claude, Codex, Gemini, and Local GPU.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "role": { "type": "string", "enum": ["auto", "fullstack", "backend", "gamedev", "data_ai", "mobile", "product_writing"] },
                    "priority": { "type": "string", "enum": ["balanced", "speed_multitask", "max_quality", "long_context", "privacy_offline"] },
                    "language": { "type": "string", "enum": ["pt", "en", "bilingual"] },
                    "multitask_load": { "type": "string", "enum": ["auto", "light", "heavy"] },
                    "stacks": { "type": "array", "items": { "type": "string" } },
                    "focus_note": { "type": "string" }
                }
            }
        },
        {
            "name": "equinox_adaptive_status",
            "description": "Return your provider-specific Adaptive Offload Frontier level (L0-L4), live PC Resource Budget headroom (RAM/VRAM/CPU/GPU idle opportunity), staggered Weekly Quota Relay status across Claude/Codex/Gemini (including Use-or-Lose windows), and real-world Net ROI curve.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "caller_provider": { "type": "string", "enum": ["claude", "codex", "gemini"], "description": "Your provider name so Equinox returns your individualized L0-L4 directive and weekly relay advice." }
                }
            }
        },
        {
            "name": "equinox_report_quota",
            "description": "Report a provider's live weekly quota usage percentage and reset timestamp/weekday back to Equinox (e.g. from /usage, quota UI, or a rate-limit banner) so the Weekly Relay and Smart Plan Optimizer stay 100% calibrated on real data.",
            "inputSchema": {
                "type": "object",
                "required": ["provider"],
                "properties": {
                    "provider": { "type": "string", "enum": ["claude", "codex", "gemini"] },
                    "weekly_used_pct": { "type": "number", "description": "Current weekly quota used percentage (0 to 100)" },
                    "remaining_pct": { "type": "number", "description": "Alternative to weekly_used_pct: remaining weekly quota percentage (0 to 100)" },
                    "reset_at": { "type": "string", "description": "Optional exact reset ISO-8601 timestamp or Unix epoch seconds" },
                    "reset_in_hours": { "type": "number", "description": "Optional hours until weekly reset (e.g. 132 for 5d 12h)" },
                    "reset_weekday": { "type": "integer", "description": "Optional weekly reset weekday (0=Mon .. 6=Sun)" },
                    "plan_tier": { "type": "string", "description": "Optional tier (e.g. pro, max_5x, max_20x, plus, ultra)" },
                    "monthly_usd": { "type": "number", "description": "Optional monthly plan price in USD" },
                    "note": { "type": "string" }
                }
            }
        },
        {
            "name": "equinox_spawn_session",
            "description": "Master Cross-Provider Session Launcher: directly open/spawn an autonomous session on a sibling provider (`claude`, `codex`, `gemini`/Antigravity, or `local` GPU) in `repo_path` with a mission prompt. Replies automatically back into Equinox Inbox on completion so multi-provider workflows never stall.",
            "inputSchema": {
                "type": "object",
                "required": ["target_provider", "repo_path", "title", "prompt"],
                "properties": {
                    "target_provider": { "type": "string", "enum": ["claude", "codex", "gemini", "local"] },
                    "requested_by": {
                        "type": "string",
                        "enum": ["claude", "codex", "gemini", "dashboard"],
                        "description": "Canonical requester identity (claude|codex|gemini|dashboard); defaults to `dashboard`."
                    },
                    "model": { "type": "string", "description": "Optional model override (e.g. sonnet, opus, gpt-6.3-astra:high, gemini-4-neon-xhigh)" },
                    "repo_path": { "type": "string" },
                    "project": { "type": "string" },
                    "title": { "type": "string" },
                    "prompt": { "type": "string" },
                    "keep_listening": { "type": "boolean", "description": "Set true for overnight / multi-wave runs so the spawned agent keeps monitoring Equinox Inbox." },
                    "allow_parallel": { "type": "boolean", "description": "Optional explicit opt-in (default false) to launch an intentional parallel session when another active session already targets the same provider and checkout." }
                }
            }
        },
        {
            "name": "equinox_session_status",
            "description": "Check the live status and output of a session spawned via `equinox_spawn_session`, or omit `session_id` to inspect the Master Relay channels, active Watchdog status, and pending dispatch queue.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string" }
                }
            }
        }
    ])
}

/// Runs MCP over stdio (`equinox mcp`). If the local `equinox serve` daemon is running,
/// forwards JSON-RPC requests to `http://127.0.0.1:<port>/mcp` so live Dashboard SSE updates stay in sync;
/// otherwise executes directly in-process against the shared SQLite DB.
pub async fn run_stdio_bridge(cfg: EquinoxConfig) -> Result<()> {
    let http_url = format!("{}/mcp", cfg.base_url());
    let http_client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_millis(1500))
        .timeout(std::time::Duration::from_secs(300))
        .build()?;

    let db = Db::open(&EquinoxConfig::db_path())?;
    let _ = brain::seed_defaults_if_empty(&db);
    let cfg_lock = Arc::new(RwLock::new(cfg.clone()));
    let engine = LocalEngineManager::new(&cfg.local_engine);
    engine.sync_policy_from_config(&cfg);
    let (tx, _) = broadcast::channel::<String>(32);

    let stdin = io::stdin();
    let mut stdout = io::stdout();

    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                });
                writeln!(stdout, "{err_resp}")?;
                stdout.flush()?;
                continue;
            }
        };

        // Try live daemon first so all providers share one global GPU FIFO queue and Dashboard SSE stays in sync.
        // Retry twice on transient connect/reset failures (covers hot zero-downtime daemon reloads seamlessly).
        let mut forwarded = None;
        for attempt in 0..3 {
            match http_client.post(&http_url).json(&req).send().await {
                Ok(resp) if resp.status().is_success() => {
                    let text = resp.text().await.unwrap_or_default();
                    forwarded = if text.trim().is_empty() {
                        Some(None)
                    } else {
                        serde_json::from_str::<Value>(&text).ok().map(Some)
                    };
                    break;
                }
                Err(_) if attempt < 2 => {
                    tokio::time::sleep(std::time::Duration::from_millis(250 * (attempt + 1) as u64)).await;
                }
                _ => break,
            }
        }

        let response = match forwarded {
            Some(resp) => resp,
            None => {
                // M17-06 + L18-01 + H4: In standalone fallback, reload latest persisted config AND
                // synchronize the existing engine's live RAM admission reserve before tool dispatch!
                if !cfg!(test) {
                    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    if method == "tools/call" {
                        if let Ok(fresh_cfg) = EquinoxConfig::load_or_init() {
                            sync_standalone_config_and_engine(&cfg_lock, &engine, fresh_cfg).await;
                        }
                    }
                }
                handle_rpc(req, &db, &cfg_lock, &engine, &tx).await
            }
        };

        if let Some(resp_val) = response {
            writeln!(stdout, "{resp_val}")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

/// H4: Atomically refreshes `cfg_lock` AND synchronizes the live `LocalEngineManager` RAM admission
/// floor whenever standalone MCP reloads persisted configuration from disk!
async fn sync_standalone_config_and_engine(
    cfg_lock: &Arc<RwLock<EquinoxConfig>>,
    engine: &LocalEngineManager,
    fresh_cfg: EquinoxConfig,
) {
    engine.sync_policy_from_config(&fresh_cfg);
    *cfg_lock.write().await = fresh_cfg;
}

/// M22-01: Formats the MCP `equinox_offload_task(wait=true)` report with authoritative failure
/// precedence (failed orders ALWAYS surface `error` first and keep any earlier `summary` strictly
/// secondary) and strict `equinox_apply_work_order` eligibility matching `apply_worktree_to_repo`.
fn format_completed_work_order_report(completed: &crate::db::WorkOrder) -> String {
    let apply_hint = if worker::is_worktree_apply_eligible(completed) {
        format!(
            "\n- **Next step:** Review the diff below, then call `equinox_apply_work_order(work_order_id=\"{}\")` to apply cleanly and remove the temp worktree.",
            completed.id
        )
    } else if completed.status == "failed" {
        "\n- **Next step:** Work Order failed — do NOT call `equinox_apply_work_order`; inspect the authoritative error below and finish directly in frontier.".to_string()
    } else if completed.worktree_path.is_some() {
        format!(
            "\n- **Next step:** Worktree edits are not eligible for `equinox_apply_work_order` (requires `status=succeeded` and `verify_passed=true`; current: `{}`, verify={:?}). Review manually.",
            completed.status, completed.verify_passed
        )
    } else if completed.use_worktree && completed.status == "applied" {
        "\n- **Mode:** Isolated worktree patch has already been applied to your workspace.".to_string()
    } else if completed.use_worktree {
        "\n- **Mode:** Isolated worktree (`use_worktree=true`), but worktree path is unavailable on disk — edits are NOT applied in-place.".to_string()
    } else {
        "\n- **Mode:** Applied directly in-place inside your workspace (no extra apply step needed).".to_string()
    };

    let failure_cat_line = completed
        .failure_category
        .map(|cat| format!("\n- Failure category: `{cat:?}`"))
        .unwrap_or_default();

    let realized_saved = crate::db::realized_work_order_tokens_saved(
        &completed.status,
        completed.verify_passed,
        completed.frontier_tokens_saved,
    );

    let outcome_section = if completed.status == "failed" {
        let auth_err = completed
            .error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("(no error message recorded)");
        let prior_summary = completed
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != auth_err);
        match prior_summary {
            Some(prev) => format!(
                "### Authoritative Error\n{auth_err}\n\n### Prior Summary (secondary context)\n{prev}"
            ),
            None => format!("### Authoritative Error\n{auth_err}"),
        }
    } else {
        format!(
            "### Summary\n{}",
            worker::authoritative_work_order_outcome(completed)
        )
    };

    let worktree_display = match completed.worktree_path.as_deref() {
        Some(p) => p,
        None if completed.use_worktree && completed.status == "applied" => "applied (cleaned)",
        None if completed.use_worktree => "isolated worktree (unavailable)",
        None => "in-place",
    };
    let branch_display = match completed.branch_name.as_deref() {
        Some(b) => b,
        None if completed.use_worktree => "detached",
        None => "none",
    };

    format!(
        "Work Order `{}` finished with status: **{}**\n- Engine: {}\n- Steps: {}/{}\n- Worktree: {} (branch: {})\n- Verify passed: {:?}{}\n- Local tokens used: {} | Realized frontier tokens saved: {}{}\n\n{}\n\n### Verification Output\n{}\n\n### Unified Diff\n```diff\n{}\n```",
        completed.id,
        completed.status,
        completed.assigned_engine,
        completed.steps_taken,
        completed.max_steps,
        worktree_display,
        branch_display,
        completed.verify_passed,
        failure_cat_line,
        completed.local_tokens_in + completed.local_tokens_out,
        realized_saved,
        apply_hint,
        outcome_section,
        completed.verify_output.as_deref().unwrap_or("(none)"),
        completed.git_diff.as_deref().unwrap_or("(no diff)")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[tokio::test]
    async fn mcp_initialize_and_shared_brain_roundtrip() {
        let dir = std::env::temp_dir().join(format!("equinox_mcp_{}", Uuid::new_v4()));
        let db = Db::open(&dir.join("test.db")).unwrap();
        let cfg = EquinoxConfig::default();
        let cfg_lock = Arc::new(RwLock::new(cfg.clone()));
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let (tx, _) = broadcast::channel::<String>(16);

        let init = handle_rpc(
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
            &db,
            &cfg_lock,
            &engine,
            &tx,
        )
        .await
        .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "equinox");

        let tools = handle_rpc(
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            &db,
            &cfg_lock,
            &engine,
            &tx,
        )
        .await
        .unwrap();
        assert!(tools["result"]["tools"].as_array().unwrap().len() >= 11);

        let _ = handle_rpc(
            json!({
                "jsonrpc":"2.0","id":3,"method":"tools/call",
                "params":{
                    "name":"equinox_memory_save",
                    "arguments":{
                        "kind":"handoff",
                        "scope":"demo-repo",
                        "title":"Codex refactored parser",
                        "content":"Moved parser to zero-copy slices; tests green.",
                        "source_provider":"codex",
                        "pinned":true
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

        let ctx = handle_rpc(
            json!({
                "jsonrpc":"2.0","id":4,"method":"tools/call",
                "params":{
                    "name":"equinox_get_context",
                    "arguments":{"scope":"demo-repo","caller_provider":"claude"}
                }
            }),
            &db,
            &cfg_lock,
            &engine,
            &tx,
        )
        .await
        .unwrap();
        let md = ctx["result"]["content"][0]["text"].as_str().unwrap();
        assert!(md.contains("Codex refactored parser"));
        assert!(md.contains("## Equinox Hub"));
        assert!(md.contains("equinox_adversarial_review"));
        assert!(md.chars().count() <= 4000);

        let curated = handle_rpc(
            json!({
                "jsonrpc":"2.0","id":5,"method":"tools/call",
                "params":{
                    "name":"equinox_arena_curate",
                    "arguments":{
                        "curated_by":"claude",
                        "replace_personal":true,
                        "tasks":[
                            {
                                "title":"JSON de contrato MCP",
                                "category":"json",
                                "prompt":"Retorne JSON com ok=true e model='local'.",
                                "must_contain":["\"ok\"", "true"],
                                "require_json":true,
                                "weight":2
                            }
                        ]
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
        let cur_txt = curated["result"]["content"][0]["text"].as_str().unwrap();
        assert!(cur_txt.contains("claude"));
        assert!(cur_txt.contains("JSON de contrato MCP"));

        // M22-01: Failed work orders MUST prioritize authoritative error over stale prior summary
        // and MUST NOT recommend `equinox_apply_work_order` even when `worktree_path` is present!
        let mut failed_wt_wo = crate::db::WorkOrder {
            id: "wo_m22_fail".into(),
            title: "Corrupt preflight".into(),
            spec: "fix".into(),
            repo_path: dir.to_string_lossy().to_string(),
            files_hint: vec![],
            verify_cmd: None,
            use_worktree: true,
            worktree_path: Some(dir.join("wt").to_string_lossy().to_string()),
            branch_name: Some("equinox/wo_m22_fail".into()),
            requested_by: "codex".into(),
            assigned_engine: "codex".into(),
            escalate_to: Some("codex".into()),
            status: "failed".into(),
            max_steps: 6,
            steps_taken: 2,
            local_tokens_in: 100,
            local_tokens_out: 50,
            frontier_tokens_saved: 0,
            verify_passed: Some(false),
            verify_output: None,
            git_diff: None,
            summary: Some("provider reports success".into()),
            error: Some("post-provider diff failed".into()),
            local_model: "rnj-1:latest".into(),
            local_model_label: None,
            task_category: "tests".into(),
            duration_ms: 500,
            diff_lines_added: 0,
            diff_lines_removed: 0,
            tool_errors: 0,
            quality_score: 0,
            audit_report: None,
            verified_patch_sha256: None,
            failure_category: Some(crate::db::WorkOrderFailureCategory::Infrastructure),
            created_at: chrono::Utc::now().to_rfc3339(),
            started_at: None,
            finished_at: None,
        };
        let fail_report = format_completed_work_order_report(&failed_wt_wo);
        let err_pos = fail_report
            .find("post-provider diff failed")
            .expect("authoritative error must appear in failed MCP report");
        let sum_pos = fail_report
            .find("provider reports success")
            .expect("prior summary retained as secondary context");
        assert!(err_pos < sum_pos, "Authoritative error MUST precede stale prior summary!");
        assert!(
            !fail_report.contains("call `equinox_apply_work_order(work_order_id="),
            "Failed worktree order MUST NOT recommend calling equinox_apply_work_order!"
        );

        // Eligible verified worktree order DOES recommend calling equinox_apply_work_order
        failed_wt_wo.status = "succeeded".into();
        failed_wt_wo.verify_passed = Some(true);
        failed_wt_wo.verified_patch_sha256 = Some("deadbeef".into());
        failed_wt_wo.error = None;
        let ok_report = format_completed_work_order_report(&failed_wt_wo);
        assert!(ok_report.contains("call `equinox_apply_work_order(work_order_id=\"wo_m22_fail\")`"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cycle45_l44_02_mcp_inbox_response_shapes_and_schema() {
        let dir = std::env::temp_dir().join(format!(
            "equinox_mcp_c45_{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("mcp_c45.db")).unwrap();
        let cfg = EquinoxConfig::default();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let cfg_lock = Arc::new(RwLock::new(cfg));
        let (tx, _rx) = broadcast::channel::<String>(16);

        let now = chrono::Utc::now().to_rfc3339();
        db.insert_agent_message(&crate::db::AgentMessage {
            id: "msg_mcp_plain".into(),
            from_provider: "claude".into(),
            to_provider: "codex".into(),
            project: "Equinox".into(),
            subject: "Plain MCP".into(),
            body: "hello".into(),
            thread_id: "thr_mcp".into(),
            kind: crate::db::AgentMessageKind::Note,
            session_outcome: None,
            status: "unread".into(),
            created_at: now,
        })
        .unwrap();

        // 1) tools/list explicitly documents both response shapes
        let list_resp = handle_rpc(
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
            &db,
            &cfg_lock,
            &engine,
            &tx,
        )
        .await
        .unwrap();
        let tools = list_resp["result"]["tools"].as_array().unwrap();
        let inbox_def = tools
            .iter()
            .find(|t| t["name"] == "equinox_agent_inbox")
            .unwrap();
        let desc = inbox_def["description"].as_str().unwrap();
        assert!(
            desc.contains("JSON array") && desc.contains("marked_read_ids") && desc.contains("protected_skipped"),
            "L44-02: equinox_agent_inbox description MUST explicitly document both response shapes!"
        );

        // 2) mark_read=false returns a JSON array with `delivery_generation`
        let read_only_resp = handle_rpc(
            json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {
                    "name": "equinox_agent_inbox",
                    "arguments": { "provider": "codex", "unread_only": true, "mark_read": false }
                }
            }),
            &db,
            &cfg_lock,
            &engine,
            &tx,
        )
        .await
        .unwrap();
        let ro_text = read_only_resp["result"]["content"][0]["text"].as_str().unwrap();
        let ro_json: Value = serde_json::from_str(ro_text).unwrap();
        assert!(ro_json.is_array(), "L44-02: mark_read=false MUST return a JSON array!");
        assert_eq!(ro_json[0]["id"], "msg_mcp_plain");
        assert_eq!(ro_json[0]["delivery_generation"], 0);

        // 3) mark_read=true returns an explicit object `{ messages, marked_read_ids, protected_skipped }`
        let mark_resp = handle_rpc(
            json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {
                    "name": "equinox_agent_inbox",
                    "arguments": { "provider": "codex", "unread_only": true, "mark_read": true }
                }
            }),
            &db,
            &cfg_lock,
            &engine,
            &tx,
        )
        .await
        .unwrap();
        let mr_text = mark_resp["result"]["content"][0]["text"].as_str().unwrap();
        let mr_json: Value = serde_json::from_str(mr_text).unwrap();
        assert!(mr_json.is_object(), "L44-02: mark_read=true MUST return structured outcome object!");
        assert_eq!(mr_json["messages"].as_array().unwrap().len(), 1);
        assert_eq!(mr_json["marked_read_ids"], json!(["msg_mcp_plain"]));
        assert_eq!(mr_json["protected_skipped"], json!([]));

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn h4_standalone_mcp_config_reload_syncs_engine_ram_reserve() {
        let mut init_cfg = EquinoxConfig::default();
        init_cfg.routing.min_free_ram_mb = 3072;
        init_cfg.local_engine.mode = "external".into();
        init_cfg.local_engine.model = "granite4:tiny-h".into();
        let cfg_lock = Arc::new(RwLock::new(init_cfg.clone()));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let body = r#"{"data":[{"id":"granite4:tiny-h"}]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        let ep = format!("http://{addr}/v1");
        let mut updated_cfg = init_cfg.clone();
        updated_cfg.routing.min_free_ram_mb = 12_288;
        updated_cfg.local_engine.endpoint = ep.clone();

        let engine = LocalEngineManager::new_for_test(&init_cfg.local_engine, Some(16_384), None)
            .with_ram_available_override_mb(6144);
        sync_standalone_config_and_engine(&cfg_lock, &engine, updated_cfg.clone()).await;
        assert_eq!(cfg_lock.read().await.routing.min_free_ram_mb, 12_288);

        let msgs = vec![json!({"role":"user","content":"compress"})];
        let err = engine
            .chat_loopback_only(&cfg_lock.read().await.local_engine, &msgs, None, 0.1, 64)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Proteção anti-crash"),
            "H4-B: Standalone MCP reload MUST enforce newly persisted 12 GiB RAM reserve on chat! got: {err}"
        );
        srv.abort();
    }

    #[tokio::test]
    async fn codex_r45_apply_work_order_distinguishes_missing_isolated_worktrees() {
        let dir = std::env::temp_dir().join(format!("eqx_r45_mcp_apply_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("test.db")).unwrap();
        let cfg = EquinoxConfig::default();
        let cfg_lock = Arc::new(RwLock::new(cfg.clone()));
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let (tx, _rx) = broadcast::channel::<String>(16);

        let mk_wo = |id: &str, status: &str, use_worktree: bool| crate::db::WorkOrder {
            id: id.into(),
            title: id.into(),
            spec: "test".into(),
            repo_path: dir.to_string_lossy().to_string(),
            files_hint: vec!["a.rs".into()],
            verify_cmd: None,
            use_worktree,
            worktree_path: None,
            branch_name: if use_worktree { Some("equinox/test".into()) } else { None },
            requested_by: "codex".into(),
            assigned_engine: "local".into(),
            escalate_to: None,
            status: status.into(),
            max_steps: 6,
            steps_taken: 2,
            local_tokens_in: 100,
            local_tokens_out: 50,
            frontier_tokens_saved: 5000,
            verify_passed: Some(true),
            verify_output: None,
            git_diff: None,
            summary: None,
            error: None,
            local_model: "qwen4".into(),
            local_model_label: None,
            task_category: "tests".into(),
            duration_ms: 500,
            diff_lines_added: 1,
            diff_lines_removed: 0,
            tool_errors: 0,
            quality_score: 90,
            audit_report: None,
            verified_patch_sha256: None,
            failure_category: None,
            created_at: chrono::Utc::now().to_rfc3339(),
            started_at: Some(chrono::Utc::now().to_rfc3339()),
            finished_at: Some(chrono::Utc::now().to_rfc3339()),
        };

        db.insert_work_order(&mk_wo("wo_missing_iso", "succeeded", true)).unwrap();
        db.insert_work_order(&mk_wo("wo_running_iso", "running", true)).unwrap();
        db.insert_work_order(&mk_wo("wo_already_applied", "applied", true)).unwrap();
        db.insert_work_order(&mk_wo("wo_inplace_ok", "succeeded", false)).unwrap();

        let call_apply = |wo_id: &str| {
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": "equinox_apply_work_order", "arguments": { "work_order_id": wo_id } }
            })
        };

        // 1) Missing isolated worktree (`use_worktree=true`, `worktree_path=None`) MUST error (NEVER claim in-place!)
        let r_iso = handle_rpc(call_apply("wo_missing_iso"), &db, &cfg_lock, &engine, &tx).await.unwrap();
        assert!(
            r_iso.get("error").is_some(),
            "Codex R45 P2 #7: missing isolated worktree MUST return error, got: {r_iso}"
        );
        assert!(
            r_iso["error"]["message"].as_str().unwrap_or("").contains("isolated worktree"),
            "Expected isolated worktree error message, got: {r_iso}"
        );

        // 2) Running work order MUST error (in progress)
        let r_run = handle_rpc(call_apply("wo_running_iso"), &db, &cfg_lock, &engine, &tx).await.unwrap();
        assert!(r_run.get("error").is_some());
        assert!(r_run["error"]["message"].as_str().unwrap_or("").contains("still in progress"));

        // 3) Already applied work order returns clear already-applied message
        let r_app = handle_rpc(call_apply("wo_already_applied"), &db, &cfg_lock, &engine, &tx).await.unwrap();
        let app_txt = r_app["result"]["content"][0]["text"].as_str().unwrap();
        assert!(app_txt.contains("already applied"));

        // 4) Explicit in-place succeeded work order (`use_worktree=false`) returns in-place message
        let r_inp = handle_rpc(call_apply("wo_inplace_ok"), &db, &cfg_lock, &engine, &tx).await.unwrap();
        let inp_txt = r_inp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(inp_txt.contains("already executed in-place"));

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
