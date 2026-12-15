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
            "instructions": "Equinox is the user's shared cross-provider AI hub, Session Relay (Passagem de Bastão), and queued local GPU Harness² worker. 1) Call equinox_get_context first to inherit shared context, pending handoffs, and active parallel sessions across Claude/Codex/Gemini. 2) Offload tests (*.test.*/*.spec.*), 3+ file batches, i18n/mocks/wiring, and parallel slices via equinox_offload_task (omit use_worktree for smart auto-mode; FIFO queue handles bursts safely without thrashing GPU/RAM; call equinox_apply_work_order to apply isolated diffs in 1 step). 3) Use equinox_handoff_session / equinox_resume_handoff to pass or pick up work seamlessly across providers."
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
    let cfg = cfg_lock.read().await.clone();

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
                    let model_label = if cfg.local_engine.model.trim().is_empty() {
                        "local GPU model".to_string()
                    } else {
                        cfg.local_engine.model.clone()
                    };
                    let is_maximum = cfg.routing.offload_mode == "maximum";
                    let directive = if is_maximum {
                        format!(
                            "\n\n## Local GPU Offload Engine (MAXIMUM SAVINGS MODE — $0 Frontier Cost)\n\
                            - **Engine:** `{model_label}` (auto-loads on demand; supports parallel Work Orders).\n\
                            - **STRICT MAXIMUM OFFLOAD POLICY:** The user enabled **Maximum Savings Mode**. You MUST act strictly as Architect, Planner, and Diff Reviewer:\n\
                              1. Delegate **ALL** code implementation, file creation/edits, tests (`*.test.*`/`*.spec.*`/`*_test.*`), i18n, mocks, refactors, and scripts to `equinox_offload_task` (split into 1–3 file Work Orders with exact paths, line ranges, and `verify_cmd`).\n\
                              2. Dispatch 2–3 independent `equinox_offload_task(..., wait=false)` calls in parallel on the free local GPU instead of spawning frontier subagents.\n\
                              3. Do **NOT** call `write_file`/`edit_file` directly unless the local worker failed twice on the same slice or for tiny <10-line one-off fixes.\n\
                            - **Zero worktree friction:** Omit `use_worktree` (Equinox auto-edits in-place with scoped diffs inside linked feature worktrees, or isolates safely on main repos where `equinox_apply_work_order` applies the diff in 1 call)."
                        )
                    } else {
                        format!(
                            "\n\n## Local GPU Offload Engine (ACTIVE — $0 Frontier Cost)\n\
                            - **Engine:** `{model_label}` (auto-loads on demand; supports parallel Work Orders).\n\
                            - **MANDATORY Offload Split:** You are the architect & reviewer. MUST delegate via `equinox_offload_task`:\n\
                              1. Writing or updating tests (`*.test.*`, `*.spec.*`, `*_test.*`, unit/integration suites).\n\
                              2. Multi-file edits (3+ files), i18n, mocks, CRUD/UI wiring, audit scripts, or mechanical refactors.\n\
                              3. Parallel independent slices — dispatch 2–3 `equinox_offload_task(..., wait=false)` in parallel on the free local GPU instead of burning quota on frontier subagents.\n\
                            - **Direct frontier edits only for:** initial architecture/SQL DDL, tiny 1-file tweaks (< 30 lines), or reviewing/polishing worker diffs.\n\
                            - **Zero worktree friction:** Omit `use_worktree` (Equinox auto-detects linked feature worktrees and edits directly in-place with scoped diffs, or isolates safely on main repos where `equinox_apply_work_order` applies the diff in 1 call)."
                        )
                    };
                    markdown.push_str(&directive);
                }
                let parallel = telemetry::build_parallel_awareness_markdown(db, &digest.scope, caller);
                if !parallel.is_empty() {
                    markdown.push_str(&parallel);
                }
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
            let req = DispatchWorkOrderReq {
                title: args
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Offloaded Task")
                    .to_string(),
                spec: args
                    .get("spec")
                    .and_then(|v| v.as_str())
                    .ok_or((-32602, "Missing required argument `spec`".to_string()))?
                    .to_string(),
                repo_path: args
                    .get("repo_path")
                    .and_then(|v| v.as_str())
                    .ok_or((-32602, "Missing required argument `repo_path`".to_string()))?
                    .to_string(),
                files_hint: args
                    .get("files_hint")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                    .unwrap_or_default(),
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
                .unwrap_or(50)
                .clamp(5, 180);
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

                    let apply_hint = if completed.worktree_path.is_some() {
                        format!(
                            "\n- **Next step:** Review the diff below, then call `equinox_apply_work_order(work_order_id=\"{}\")` to apply cleanly and remove the temp worktree.",
                            completed.id
                        )
                    } else {
                        "\n- **Mode:** Applied directly in-place inside your workspace (no extra apply step needed).".to_string()
                    };

                    let report = format!(
                        "Work Order `{}` finished with status: **{}**\n- Engine: {}\n- Steps: {}/{}\n- Worktree: {} (branch: {})\n- Verify passed: {:?}\n- Local tokens used: {} | Est. frontier tokens saved: {}{}\n\n### Summary\n{}\n\n### Verification Output\n{}\n\n### Unified Diff\n```diff\n{}\n```",
                        completed.id,
                        completed.status,
                        completed.assigned_engine,
                        completed.steps_taken,
                        completed.max_steps,
                        completed.worktree_path.as_deref().unwrap_or("in-place"),
                        completed.branch_name.as_deref().unwrap_or("none"),
                        completed.verify_passed,
                        completed.local_tokens_in + completed.local_tokens_out,
                        completed.frontier_tokens_saved,
                        apply_hint,
                        completed
                            .summary
                            .as_deref()
                            .or(completed.error.as_deref())
                            .unwrap_or("(none)"),
                        completed.verify_output.as_deref().unwrap_or("(none)"),
                        completed.git_diff.as_deref().unwrap_or("(no diff)")
                    );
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
                    .map(|p| format!(" (position #{p} in local FIFO queue)"))
                    .unwrap_or_default();
                Ok(tool_text_ok(&format!(
                    "Queued Work Order `{}` asynchronously{qpos}. Poll via equinox_work_order_status.",
                    wo.id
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
                .unwrap_or(0)
                .min(45);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait_secs);
            let wo = loop {
                let cur = db
                    .get_work_order(id)
                    .map_err(|e| (-32000, e.to_string()))?
                    .ok_or((-32000, format!("Work order `{id}` not found")))?;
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
            Ok(tool_text_ok(
                &serde_json::to_string_pretty(&json!({"work_order": wo, "steps": steps})).unwrap(),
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
                return Ok(tool_text_ok(&format!(
                    "Work Order `{id}` already executed in-place inside `{}` (status: {}). Its edits are already on disk — no separate apply step is required.",
                    existing.repo_path, existing.status
                )));
            }
            let applied = worker::apply_worktree_to_repo(db, id)
                .map_err(|e| (-32000, e.to_string()))?;
            let _ = tx.send(
                json!({"type": "work_order_updated", "data": {"id": applied.id, "status": applied.status}})
                    .to_string(),
            );
            Ok(tool_text_ok(&format!(
                "Applied Work Order `{}` cleanly to `{}` and removed its temporary worktree/branch.",
                applied.id, applied.repo_path
            )))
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
            let run = scheduler::run_task(db.clone(), cfg, engine.clone(), tx.clone(), task_id)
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
            "description": "Harness² Local GPU Offload ($0 frontier cost): dispatch granular implementation, tests, i18n, mocks, UI/API wiring, or refactoring Work Orders (1-3 files each) to the user's local LLM worker. Supports parallel fan-out via wait=false. Omit use_worktree for smart auto-mode (in-place scoped diff inside linked feature worktrees; isolated ~/.equinox/worktrees on main repos, apply in 1 call via equinox_apply_work_order).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": { "type": "string" },
                    "spec": { "type": "string", "description": "Detailed step-by-step specification with exact file paths, approximate line ranges, and acceptance criteria" },
                    "repo_path": { "type": "string", "description": "Absolute path to target repository, linked worktree, or subdirectory (e.g. repo/web)" },
                    "files_hint": { "type": "array", "items": { "type": "string" } },
                    "verify_cmd": { "type": "string", "description": "Test/lint/build command to validate edits" },
                    "use_worktree": { "type": "boolean", "description": "Optional. Omit for smart auto-mode (in-place when already inside a linked feature worktree; isolated worktree on main checkouts). Set false to edit uncommitted files directly, true to force isolation." },
                    "requested_by": { "type": "string", "description": "Calling provider (claude | codex | gemini)" },
                    "target_engine": { "type": "string", "enum": ["local", "codex", "gemini", "claude"], "description": "Execution engine: 'local' (default, free local GPU — best for atomic 1-2 file slices, tests, i18n, mocks) or 'codex'/'gemini'/'claude' (delegate heavy multi-file coding to a sibling paid subscription CLI)" },
                    "max_steps": { "type": "integer" },
                    "wait": { "type": "boolean", "description": "Wait up to wait_timeout_secs before returning async handle (default true; set false to launch 2-3 Work Orders in parallel on the local GPU)" },
                    "wait_timeout_secs": { "type": "integer", "description": "Max seconds to wait synchronously before returning work_order_id for polling (default 50)" }
                },
                "required": ["title", "spec", "repo_path"]
            }
        },
        {
            "name": "equinox_work_order_status",
            "description": "Inspect status, step trace, verification output, and unified git diff of an Equinox Work Order. Pass wait_secs (up to 45) to wait cleanly until completion instead of polling repeatedly.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "work_order_id": { "type": "string" },
                    "wait_secs": { "type": "integer", "description": "Optional seconds (0-45) to wait for queued/running Work Order to finish before returning (default 0)" }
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
        }
    ])
}

/// Runs MCP over stdio (`equinox mcp`). If the local `equinox serve` daemon is running,
/// forwards JSON-RPC requests to `http://127.0.0.1:<port>/mcp` so live Dashboard SSE updates stay in sync;
/// otherwise executes directly in-process against the shared SQLite DB.
pub async fn run_stdio_bridge(cfg: EquinoxConfig) -> Result<()> {
    let http_url = format!("{}/mcp", cfg.base_url());
    let http_client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .build()?;

    let db = Db::open(&EquinoxConfig::db_path())?;
    let _ = brain::seed_defaults_if_empty(&db);
    let cfg_lock = Arc::new(RwLock::new(cfg.clone()));
    let engine = LocalEngineManager::new(&cfg.local_engine);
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

        // Try live daemon first so dashboard updates in real time
        let forwarded = match http_client.post(&http_url).json(&req).send().await {
            Ok(resp) if resp.status().is_success() => {
                let text = resp.text().await.unwrap_or_default();
                if text.trim().is_empty() {
                    Some(None)
                } else {
                    serde_json::from_str::<Value>(&text).ok().map(Some)
                }
            }
            _ => None,
        };

        let response = match forwarded {
            Some(resp) => resp,
            None => handle_rpc(req, &db, &cfg_lock, &engine, &tx).await,
        };

        if let Some(resp_val) = response {
            writeln!(stdout, "{resp_val}")?;
            stdout.flush()?;
        }
    }
    Ok(())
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
        assert!(md.contains("Local GPU Offload Engine"));
        assert!(md.contains("equinox_apply_work_order"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
