use crate::brain;
use crate::config::{EquinoxConfig, LocalEngineConfig};
use crate::db::{Db, ScheduledTask, TaskRun};
use crate::llm::LocalEngineManager;
use crate::notify;
use crate::providers;
use crate::worker;
use anyhow::{Result, anyhow};
use chrono::{DateTime, Datelike, Local, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use uuid::Uuid;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CreateTaskReq {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub tier: String, // t0_script | t1_local | t2_hybrid | t3_frontier
    pub provider: String, // script | local | claude | codex | gemini
    pub escalate_provider: Option<String>,
    pub schedule: String, // 5-field cron or "manual"
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_notify")]
    pub notify_policy: String, // always | failed_only
    pub command: Option<String>,
    pub prompt: Option<String>,
    pub repo_path: Option<String>,
}

fn default_notify() -> String {
    "always".to_string()
}

pub fn create_task(db: &Db, req: CreateTaskReq) -> Result<ScheduledTask> {
    let now = Utc::now().to_rfc3339();
    let id = format!("tsk_{}", &Uuid::new_v4().simple().to_string()[..10]);
    let task = ScheduledTask {
        id,
        name: req.name,
        description: req.description,
        source: "equinox".to_string(),
        source_path: None,
        tier: req.tier,
        provider: req.provider,
        escalate_provider: req.escalate_provider.filter(|s| !s.trim().is_empty()),
        schedule: if req.schedule.trim().is_empty() {
            "manual".to_string()
        } else {
            req.schedule.trim().to_string()
        },
        rrule_raw: None,
        enabled: req.enabled,
        notify_policy: req.notify_policy,
        command: req.command.filter(|s| !s.trim().is_empty()),
        prompt: req.prompt.filter(|s| !s.trim().is_empty()),
        repo_path: req.repo_path.filter(|s| !s.trim().is_empty()),
        last_run_at: None,
        last_status: None,
        created_at: now.clone(),
        updated_at: now,
    };
    db.upsert_task(&task)?;
    Ok(task)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportSummary {
    pub imported: usize,
    #[serde(default)]
    pub synced: usize,
    pub tasks: Vec<ScheduledTask>,
}

#[derive(Debug, Clone, Default)]
struct ClaudeScheduledMeta {
    display_name: Option<String>,
    cron_expression: Option<String>,
    cwd: Option<String>,
}

fn discover_claude_scheduled_metadata(config_dir: Option<&Path>) -> HashMap<String, ClaudeScheduledMeta> {
    let mut out: HashMap<String, ClaudeScheduledMeta> = HashMap::new();
    let Some(cfg_dir) = config_dir else {
        return out;
    };
    let claude_root = cfg_dir.join("Claude");
    if !claude_root.is_dir() {
        return out;
    }

    // Collect candidate `scheduled-tasks.json` files ordered oldest -> newest so freshest metadata wins.
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for subdir in ["claude-code-sessions", "scheduled-task-grants", "local-agent-mode-sessions"] {
        let base = claude_root.join(subdir);
        if !base.is_dir() {
            continue;
        }
        collect_scheduled_tasks_json(&base, 0, &mut candidates);
    }
    candidates.sort_by_key(|(mtime, _)| *mtime);

    for (_, path) in candidates {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let Some(items) = val.get("scheduledTasks").and_then(|v| v.as_array()) else {
            continue;
        };
        for item in items {
            let Some(id) = item.get("id").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let entry = out.entry(id.to_string()).or_default();
            if let Some(dn) = item.get("displayName").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                entry.display_name = Some(dn.to_string());
            }
            if let Some(cron) = item.get("cronExpression").and_then(|v| v.as_str()).map(str::trim).filter(|s| is_valid_5_field_cron(s)) {
                entry.cron_expression = Some(cron.to_string());
            }
            if let Some(cwd) = item.get("cwd").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                entry.cwd = Some(cwd.to_string());
            }
        }
    }
    out
}

fn collect_scheduled_tasks_json(dir: &Path, depth: usize, out: &mut Vec<(std::time::SystemTime, PathBuf)>) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_scheduled_tasks_json(&path, depth + 1, out);
        } else if path.file_name().and_then(|n| n.to_str()) == Some("scheduled-tasks.json") {
            let mtime = path
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            out.push((mtime, path));
        }
    }
}

fn is_valid_5_field_cron(expr: &str) -> bool {
    expr.split_whitespace().count() == 5
}

/// Non-destructive discovery & import of existing Claude Code scheduled tasks & Codex automations.
/// Newly imported tasks start with `enabled = false` so Equinox never double-fires alongside Claude/Codex,
/// and re-importing preserves user toggles, tiers, prompts, and custom schedules on existing rows.
pub fn import_external_tasks(db: &Db) -> Result<ImportSummary> {
    let Some(home) = dirs::home_dir() else {
        return Ok(ImportSummary {
            imported: 0,
            synced: 0,
            tasks: vec![],
        });
    };
    let config_dir = dirs::config_dir();
    import_external_tasks_from_dirs(db, &home, config_dir.as_deref())
}

pub(crate) fn import_external_tasks_from_dirs(
    db: &Db,
    home: &Path,
    config_dir: Option<&Path>,
) -> Result<ImportSummary> {
    let mut newly_imported_tasks = Vec::new();
    let mut synced_existing = 0usize;
    let now = Utc::now().to_rfc3339();
    let claude_meta = discover_claude_scheduled_metadata(config_dir);

    // 1. Claude Code scheduled tasks: ~/.claude/scheduled-tasks/<slug>/SKILL.md
    //    enriched with cronExpression, cwd, and displayName from Claude Desktop `scheduled-tasks.json`.
    let claude_dir = home.join(".claude").join("scheduled-tasks");
    if claude_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&claude_dir) {
            for entry in entries.flatten() {
                let skill_file = entry.path().join("SKILL.md");
                if !skill_file.is_file() {
                    continue;
                }
                if let Ok(raw) = std::fs::read_to_string(&skill_file) {
                    let slug = entry.file_name().to_string_lossy().to_string();
                    let (parsed_name, desc, body) = parse_skill_markdown(&raw, &slug);
                    let meta = claude_meta.get(&slug);
                    let name = if parsed_name.trim().is_empty() || parsed_name.trim() == slug {
                        meta.and_then(|m| m.display_name.clone()).unwrap_or(parsed_name)
                    } else {
                        parsed_name
                    };
                    let schedule = meta
                        .and_then(|m| m.cron_expression.clone())
                        .unwrap_or_else(|| "manual".to_string());
                    let repo_path = meta.and_then(|m| m.cwd.clone());
                    let id = format!("imp_claude_{slug}");
                    let lower = body.to_lowercase();
                    let (tier, provider, escalate) = if lower.contains("classify") || lower.contains("synthetic") {
                        ("t1_local", "local", Some("claude".to_string()))
                    } else {
                        ("t2_hybrid", "local", Some("claude".to_string()))
                    };

                    let task = ScheduledTask {
                        id,
                        name,
                        description: desc,
                        source: "claude_import".to_string(),
                        source_path: Some(skill_file.to_string_lossy().to_string()),
                        tier: tier.to_string(),
                        provider: provider.to_string(),
                        escalate_provider: escalate,
                        schedule,
                        rrule_raw: None,
                        enabled: false,
                        notify_policy: "always".to_string(),
                        command: None,
                        prompt: Some(body),
                        repo_path,
                        last_run_at: None,
                        last_status: None,
                        created_at: now.clone(),
                        updated_at: now.clone(),
                    };
                    match db.upsert_imported_task(&task) {
                        Ok(true) => newly_imported_tasks.push(task),
                        Ok(false) => synced_existing += 1,
                        Err(_) => {}
                    }
                }
            }
        }
    }

    // 2. Codex automations: ~/.codex/automations/<uuid>/automation.toml
    let codex_dir = home.join(".codex").join("automations");
    if codex_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&codex_dir) {
            for entry in entries.flatten() {
                let toml_file = entry.path().join("automation.toml");
                if !toml_file.is_file() {
                    continue;
                }
                if let Ok(raw) = std::fs::read_to_string(&toml_file) {
                    if let Ok(val) = raw.parse::<toml::Value>() {
                        let cid = val
                            .get("id")
                            .and_then(|v| v.as_str())
                            .map(String::from)
                            .unwrap_or_else(|| entry.file_name().to_string_lossy().to_string());
                        let name = val
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("Codex Automation")
                            .to_string();
                        let prompt = val
                            .get("prompt")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let rrule = val
                            .get("rrule")
                            .and_then(|v| v.as_str())
                            .map(String::from);
                        let cron_expr = rrule
                            .as_deref()
                            .and_then(rrule_to_cron)
                            .unwrap_or_else(|| "manual".to_string());
                        let repo_path = val
                            .get("cwds")
                            .and_then(|v| v.as_array())
                            .and_then(|arr| {
                                arr.iter()
                                    .filter_map(|v| v.as_str())
                                    .map(str::trim)
                                    .find(|s| !s.is_empty())
                                    .map(String::from)
                            });
                        let codex_paused = val
                            .get("status")
                            .and_then(|v| v.as_str())
                            .is_some_and(|s| s.eq_ignore_ascii_case("PAUSED"));
                        let notify = match val.get("notification_policy").and_then(|v| v.as_str()) {
                            Some("failed_runs_only") => "failed_only".to_string(),
                            _ => "always".to_string(),
                        };

                        let lower = format!("{} {}", name, prompt).to_lowercase();
                        let (tier, provider) = if lower.contains("backup") || lower.contains("somente leitura") {
                            ("t2_hybrid", "local")
                        } else {
                            ("t1_local", "local")
                        };

                        let id = format!("imp_codex_{}", &cid[..cid.len().min(12)]);
                        let description = if codex_paused {
                            format!("Imported from Codex automation ({cid}) [Pausada no Codex]")
                        } else {
                            format!("Imported from Codex automation ({cid})")
                        };
                        let task = ScheduledTask {
                            id,
                            name: name.clone(),
                            description,
                            source: "codex_import".to_string(),
                            source_path: Some(toml_file.to_string_lossy().to_string()),
                            tier: tier.to_string(),
                            provider: provider.to_string(),
                            escalate_provider: Some("codex".to_string()),
                            schedule: cron_expr,
                            rrule_raw: rrule,
                            enabled: false,
                            notify_policy: notify,
                            command: None,
                            prompt: Some(prompt),
                            repo_path,
                            last_run_at: None,
                            last_status: None,
                            created_at: now.clone(),
                            updated_at: now.clone(),
                        };
                        match db.upsert_imported_task(&task) {
                            Ok(true) => newly_imported_tasks.push(task),
                            Ok(false) => synced_existing += 1,
                            Err(_) => {}
                        }
                    }
                }
            }
        }
    }

    if !newly_imported_tasks.is_empty() {
        let _ = db.log_event(
            "task_run",
            "equinox",
            &format!("{} nova(s) rotina(s) importada(s) do Claude/Codex", newly_imported_tasks.len()),
            "Começam pausadas no Equinox para nunca duplicar agendamentos ativos; ajustes existentes foram preservados.",
            0,
            0,
        );
    }

    Ok(ImportSummary {
        imported: newly_imported_tasks.len(),
        synced: synced_existing,
        tasks: newly_imported_tasks,
    })
}

pub async fn run_task(
    db: Db,
    cfg: EquinoxConfig,
    engine: LocalEngineManager,
    tx: broadcast::Sender<String>,
    task_id: String,
    is_manual: bool,
) -> Result<TaskRun> {
    let task = db
        .get_task(&task_id)?
        .ok_or_else(|| anyhow!("Scheduled task `{task_id}` not found"))?;

    // P1-18: Validate required command/prompt BEFORE inserting a "running" task_run record so
    // misconfigured routines can never leave permanently stuck "running" rows in SQLite.
    match task.tier.as_str() {
        "t0_script" => {
            if task
                .command
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none()
            {
                return Err(anyhow!("T0 script task `{}` has no command set", task.name));
            }
        }
        "t1_local" => {
            if task
                .prompt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none()
            {
                return Err(anyhow!("T1 local task `{}` has no prompt", task.name));
            }
        }
        "t2_hybrid" => {
            if task
                .prompt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none()
            {
                return Err(anyhow!("T2 hybrid task `{}` has no prompt", task.name));
            }
        }
        _ => {
            if task
                .prompt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none()
            {
                return Err(anyhow!("T3 frontier task `{}` has no prompt", task.name));
            }
        }
    }

    let started = Utc::now().to_rfc3339();
    let t0 = Instant::now();
    let mut run = TaskRun {
        id: format!("run_{}", &Uuid::new_v4().simple().to_string()[..10]),
        task_id: task.id.clone(),
        tier_used: task.tier.clone(),
        provider_used: task.provider.clone(),
        status: "running".to_string(),
        escalated: false,
        silent: false,
        output: String::new(),
        local_tokens: 0,
        frontier_tokens_saved: 0,
        duration_ms: 0,
        started_at: started.clone(),
        finished_at: None,
    };
    db.insert_task_run(&run)?;
    emit_sse(&tx, "task_run_updated", json!({"task_id": task.id, "run_id": run.id, "status": "running"}));

    let work_dir = task
        .repo_path
        .as_deref()
        .map(Path::new)
        .filter(|p| p.exists())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| ".".into()));

    match task.tier.as_str() {
        "t0_script" => {
            let cmd = task
                .command
                .as_deref()
                .ok_or_else(|| anyhow!("T0 script task `{}` has no command set", task.name))?;
            let work_dir_owned = work_dir.clone();
            let cmd_owned = cmd.to_string();
            let (ok, out) = tokio::task::spawn_blocking(move || {
                worker::run_shell_in_dir(&work_dir_owned, &cmd_owned)
            })
            .await
            .unwrap_or_else(|e| (false, format!("Script execution panicked/cancelled: {e}")));
            run.provider_used = "script".to_string();
            run.output = out.clone();
            if ok {
                run.status = "succeeded".to_string();
                run.silent = task.notify_policy == "failed_only";
                run.frontier_tokens_saved = 8_000;
            } else if let Some(esc) = task.escalate_provider.as_deref() {
                let esc_prompt = format!(
                    "Scheduled T0 check `{}` FAILED.\nCommand: `{}`\nOutput:\n{}\n\nDiagnose root cause and recommend next action concisely.",
                    task.name, cmd, out
                );
                let local_cfg = if esc == "local" {
                    resolve_local_automation_lane(&cfg, &engine, true)
                        .await
                        .unwrap_or_else(|_| cfg.local_engine.clone())
                } else {
                    cfg.local_engine.clone()
                };
                match run_provider_prompt_with_local_cfg(
                    &db,
                    &cfg,
                    &local_cfg,
                    &engine,
                    esc,
                    &esc_prompt,
                    task.repo_path.as_deref(),
                )
                .await
                {
                    Ok((esc_out, loc_tok)) => {
                        run.status = "escalated".to_string();
                        run.escalated = true;
                        run.provider_used = esc.to_string();
                        run.local_tokens = loc_tok;
                        run.output = format!("--- T0 SCRIPT FAILED ---\n{out}\n\n--- ESCALATED TO {esc} ---\n{esc_out}");
                    }
                    Err(e) => {
                        run.status = "failed".to_string();
                        run.output = format!("{out}\n\nEscalation to {esc} also failed: {e}");
                    }
                }
            } else {
                run.status = "failed".to_string();
            }
        }
        "t1_local" => {
            match resolve_local_automation_lane(&cfg, &engine, is_manual).await {
                Err(skip_reason) => {
                    run.status = "skipped".to_string();
                    run.provider_used = "local".to_string();
                    run.output = skip_reason;
                    run.silent = true;
                }
                Ok(local_cfg) => {
                    let prompt = task
                        .prompt
                        .as_deref()
                        .ok_or_else(|| anyhow!("T1 local task `{}` has no prompt", task.name))?;
                    match run_provider_prompt_with_local_cfg(
                        &db,
                        &cfg,
                        &local_cfg,
                        &engine,
                        "local",
                        prompt,
                        task.repo_path.as_deref(),
                    )
                    .await
                    {
                        Ok((out, loc_tok)) => {
                            run.status = "succeeded".to_string();
                            run.provider_used = "local".to_string();
                            run.output = out;
                            run.local_tokens = loc_tok;
                            run.frontier_tokens_saved = loc_tok + 10_000;
                            run.silent = task.notify_policy == "failed_only";
                        }
                        Err(e) => {
                            run.status = "failed".to_string();
                            run.output = format!("Local LLM execution failed: {e}");
                        }
                    }
                }
            }
        }
        "t2_hybrid" => {
            match resolve_local_automation_lane(&cfg, &engine, is_manual).await {
                Err(skip_reason) => {
                    run.status = "skipped".to_string();
                    run.provider_used = "local".to_string();
                    run.output = skip_reason;
                    run.silent = true;
                }
                Ok(local_cfg) => {
                    let prompt = task
                        .prompt
                        .as_deref()
                        .ok_or_else(|| anyhow!("T2 hybrid task `{}` has no prompt", task.name))?;
                    let wrapped = format!(
                        "Execute this routine task locally first. If you lack required tools/access or detect a critical failure requiring a frontier model, start your reply with `ESCALATE:` and summarize what you found.\n\n{prompt}"
                    );
                    let local_attempt = run_provider_prompt_with_local_cfg(
                        &db,
                        &cfg,
                        &local_cfg,
                        &engine,
                        "local",
                        &wrapped,
                        task.repo_path.as_deref(),
                    )
                    .await;
                    match local_attempt {
                        Ok((out, loc_tok)) if !out.trim_start().starts_with("ESCALATE:") => {
                            run.status = "succeeded".to_string();
                            run.provider_used = "local".to_string();
                            run.output = out;
                            run.local_tokens = loc_tok;
                            run.frontier_tokens_saved = loc_tok + 12_000;
                            run.silent = task.notify_policy == "failed_only";
                        }
                        other => {
                            let reason = match other {
                                Ok((out, loc_tok)) => {
                                    run.local_tokens = loc_tok;
                                    out
                                }
                                Err(e) => format!("Local engine unavailable/failed: {e}"),
                            };
                            // R2-P1-01: Respect explicit opt-out (`escalate_provider = Some("none")`) on
                            // `t2_hybrid` so local failures NEVER transmit prompts to cloud when opted out.
                            let explicit_opt_out = task
                                .escalate_provider
                                .as_deref()
                                .map(str::trim)
                                .is_some_and(|s| s.eq_ignore_ascii_case("none"));
                            if explicit_opt_out {
                                run.status = "failed".to_string();
                                run.provider_used = "local".to_string();
                                run.output = format!("{reason}\n\nEscalation disabled for this routine.");
                            } else {
                                let target = task
                                    .escalate_provider
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or(&cfg.routing.default_escalate_provider);
                                let esc_prompt = format!(
                                    "Equinox Tier-2 Hybrid Escalation for scheduled task `{}`.\nLocal first-pass note:\n{}\n\nOriginal task instructions:\n{}",
                                    task.name, reason, prompt
                                );
                                match run_provider_prompt_with_local_cfg(
                                    &db,
                                    &cfg,
                                    &local_cfg,
                                    &engine,
                                    target,
                                    &esc_prompt,
                                    task.repo_path.as_deref(),
                                )
                                .await
                                {
                                    Ok((esc_out, _)) => {
                                        run.status = "escalated".to_string();
                                        run.escalated = true;
                                        run.provider_used = target.to_string();
                                        run.output = format!("--- LOCAL TRIAGE ---\n{reason}\n\n--- ESCALATED TO {target} ---\n{esc_out}");
                                    }
                                    Err(e) => {
                                        run.status = "failed".to_string();
                                        run.output = format!("{reason}\n\nEscalation to {target} failed: {e}");
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        _ => {
            // t3_frontier
            let prompt = task
                .prompt
                .as_deref()
                .ok_or_else(|| anyhow!("T3 frontier task `{}` has no prompt", task.name))?;
            match run_provider_prompt_with_local_cfg(
                &db,
                &cfg,
                &cfg.local_engine,
                &engine,
                &task.provider,
                prompt,
                task.repo_path.as_deref(),
            )
            .await
            {
                Ok((out, _)) => {
                    run.status = "succeeded".to_string();
                    run.provider_used = task.provider.clone();
                    run.output = out;
                    run.silent = task.notify_policy == "failed_only";
                }
                Err(e) => {
                    run.status = "failed".to_string();
                    run.output = format!("Frontier CLI `{}` failed: {e}", task.provider);
                }
            }
        }
    }

    run.duration_ms = t0.elapsed().as_millis() as i64;
    let finished = Utc::now().to_rfc3339();
    run.finished_at = Some(finished.clone());
    db.update_task_run(&run)?;
    db.mark_task_run_result(&task.id, &run.status, &finished)?;

    let _ = db.log_event(
        "task_run",
        &run.provider_used,
        &format!("Task {} [{}] -> {}", task.name, run.tier_used, run.status),
        &run.output.chars().take(200).collect::<String>(),
        run.local_tokens,
        run.frontier_tokens_saved,
    );

    if !run.silent {
        let notif_title = match run.status.as_str() {
            "failed" => format!("Equinox — Rotina falhou: {}", task.name),
            "escalated" => format!("Equinox — Escalada ({}): {}", run.provider_used, task.name),
            _ => format!("Equinox — Rotina concluída: {}", task.name),
        };
        let snippet: String = run.output.chars().take(120).collect();
        notify::send_desktop_notification(&notif_title, &snippet);
    }

    emit_sse(
        &tx,
        "task_run_updated",
        json!({"task_id": task.id, "run_id": run.id, "status": run.status}),
    );

    Ok(run)
}

/// Picks the local inference lane for scheduled/manual `t1_local` & `t2_hybrid` routines:
/// - Defers scheduled runs ONLY while a real coding Work Order occupies the local GPU queue.
/// - Whenever Magnitude is already warm in VRAM, routes directly onto the loopback Magnitude
///   coder lane instead of skipping routines for 6 hours or evicting VRAM with Ollama!
async fn resolve_local_automation_lane(
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    is_manual: bool,
) -> std::result::Result<LocalEngineConfig, String> {
    if !is_manual && !worker::queue_is_empty() {
        return Err("Adiado: GPU local ocupada por Work Order em andamento.".to_string());
    }
    if engine
        .is_magnitude_warm(LocalEngineManager::MAGNITUDE_WARM_WINDOW_SECS)
        .await
    {
        let coder_cfg = cfg.local_engine.for_coder_role();
        if LocalEngineConfig::is_magnitude_endpoint(&coder_cfg.endpoint)
            && LocalEngineManager::is_loopback_endpoint(&coder_cfg.endpoint)
        {
            return Ok(coder_cfg);
        }
        if !is_manual {
            return Err("Adiado para preservar o modelo Magnitude carregado na VRAM.".to_string());
        }
    }
    Ok(cfg.local_engine.clone())
}

async fn run_provider_prompt_with_local_cfg(
    db: &Db,
    cfg: &EquinoxConfig,
    local_cfg: &LocalEngineConfig,
    engine: &LocalEngineManager,
    provider: &str,
    prompt: &str,
    cwd: Option<&str>,
) -> Result<(String, i64)> {
    let digest = brain::build_compact_digest(db, None, provider, 1600)
        .map(|d| d.markdown)
        .unwrap_or_default();
    if provider == "local" {
        let msgs = vec![
            json!({"role": "system", "content": format!("You are Equinox Local Automation Runner. Be concise, accurate, and follow all constraints.\n\n{digest}")}),
            json!({"role": "user", "content": prompt}),
        ];
        let resp = engine
            .chat_loopback_only(local_cfg, &msgs, None, 0.2, 2048)
            .await?;
        Ok((resp.content, resp.prompt_tokens + resp.completion_tokens))
    } else {
        let full = format!("{digest}\n---\n{prompt}");
        let out = providers::run_subscription_cli(cfg, provider, &full, cwd).await?;
        Ok((out, 0))
    }
}

pub fn spawn_scheduler_loop(
    db: Db,
    cfg_lock: std::sync::Arc<tokio::sync::RwLock<EquinoxConfig>>,
    engine: LocalEngineManager,
    tx: broadcast::Sender<String>,
) {
    tokio::spawn(async move {
        let mut last_tick_minute = String::new();
        loop {
            tokio::time::sleep(Duration::from_secs(15)).await;
            let cfg = cfg_lock.read().await.clone();

            // Reclaim GPU VRAM automatically if managed llama-server has been idle
            if engine.maybe_unload_if_idle(cfg.local_engine.idle_unload_secs).await {
                let _ = db.log_event(
                    "engine",
                    "local",
                    "Auto-unloaded local VRAM after idle TTL",
                    &format!("Idle exceeded {}s; freed GPU memory.", cfg.local_engine.idle_unload_secs),
                    0,
                    0,
                );
                emit_sse(&tx, "engine_updated", json!({"status": "idle_unloaded"}));
            }

            let now_local = Local::now();
            let minute_key = now_local.format("%Y-%m-%d %H:%M %z").to_string();
            if minute_key == last_tick_minute {
                continue;
            }
            last_tick_minute = minute_key.clone();
            let utc_minute_prefix = now_local
                .with_timezone(&Utc)
                .format("%Y-%m-%dT%H:%M")
                .to_string();

            // v4.0: Equinox Ombro watcher — notifies natively when a session newly needs attention
            {
                let db_o = db.clone();
                let cfg_o = cfg.clone();
                tokio::spawn(async move {
                    let _ = tokio::task::spawn_blocking(move || {
                        crate::ombro::maybe_notify_ombro_changes(&db_o, &cfg_o);
                    })
                    .await;
                });
            }

            // Pillar 2: Idle-Time Free Local GPU Analyst (checks every 2 minutes; runs only when PC/GPU are truly idle)
            if now_local.minute() % 2 == 0 {
                let db_i = db.clone();
                let cfg_i = cfg.clone();
                let eng_i = engine.clone();
                let tx_i = tx.clone();
                tokio::spawn(async move {
                    let _ = crate::insights::maybe_run_idle_insights(&db_i, &cfg_i, &eng_i, &tx_i).await;
                });
            }
            // v5.0: Passive Auto-Mem (claude-mem style across Claude + Codex + Antigravity) every 20m when idle
            if now_local.minute() % 20 == 0 && cfg.routing.auto_wiki_enabled && worker::queue_is_empty() {
                let db_w = db.clone();
                let cfg_w = cfg.clone();
                let eng_w = engine.clone();
                let tx_w = tx.clone();
                tokio::spawn(async move {
                    let _ = crate::wiki::run_passive_auto_mem(&db_w, &cfg_w, &eng_w, &tx_w, true).await;
                });
            }

            // v3.0: Idle AutoResearch local model shootout (checks every 15 min; runs at most 1x / 72h when PC idle >= 20m)
            if now_local.minute() % 15 == 0 {
                let db_a = db.clone();
                let cfg_a = cfg.clone();
                let eng_a = engine.clone();
                let tx_a = tx.clone();
                tokio::spawn(async move {
                    crate::kaizen::maybe_run_idle_autoresearch(&db_a, &cfg_a, &eng_a, &tx_a).await;
                });
            }

            // Glass-Box Opt-In Telemetry & Empirical Benchmark (checks hourly at :17; no-op when level == "off")
            if now_local.minute() == 17 && cfg.telemetry.is_enabled() {
                let db_t = db.clone();
                let cfg_lock_t = cfg_lock.clone();
                tokio::spawn(async move {
                    crate::telemetry_upload::maybe_run_periodic_telemetry(db_t, cfg_lock_t).await;
                });
            }

            if let Ok(tasks) = db.list_tasks() {
                for task in tasks.into_iter().filter(|t| t.enabled && t.schedule != "manual") {
                    if cron_matches_now(&task.schedule, &now_local) {
                        if !db
                            .try_claim_scheduled_minute(&task.id, &minute_key, &utc_minute_prefix)
                            .unwrap_or(false)
                        {
                            continue;
                        }
                        let db_c = db.clone();
                        let cfg_c = cfg.clone();
                        let eng_c = engine.clone();
                        let tx_c = tx.clone();
                        let tid = task.id.clone();
                        tokio::spawn(async move {
                            let _ = run_task(db_c, cfg_c, eng_c, tx_c, tid, false).await;
                        });
                    }
                }
            }
        }
    });
}

fn parse_skill_markdown(raw: &str, fallback_name: &str) -> (String, String, String) {
    let mut name = fallback_name.to_string();
    let mut desc = String::new();
    let mut body = raw.to_string();

    if let Some(rest) = raw.strip_prefix("---") {
        if let Some(end_idx) = rest.find("\n---") {
            let fm = &rest[..end_idx];
            body = rest[end_idx + 4..].trim().to_string();
            for line in fm.lines() {
                if let Some(v) = line.strip_prefix("name:") {
                    name = v.trim().trim_matches('"').to_string();
                } else if let Some(v) = line.strip_prefix("description:") {
                    desc = v.trim().trim_matches('"').to_string();
                }
            }
        }
    }
    (name, desc, body)
}

pub fn rrule_to_cron(rrule: &str) -> Option<String> {
    let mut hour: Option<u32> = None;
    let mut minute: Option<u32> = None;
    let mut interval: Option<u32> = None;
    let mut byday: Option<String> = None;
    let mut freq = String::new();
    for part in rrule.split(';') {
        let mut kv = part.splitn(2, '=');
        let k = kv.next()?.trim().to_uppercase();
        let v = kv.next()?.trim();
        match k.as_str() {
            "FREQ" => freq = v.to_uppercase(),
            "BYHOUR" => hour = v.parse().ok(),
            "BYMINUTE" => minute = v.parse().ok(),
            "INTERVAL" => interval = v.parse().ok(),
            "BYDAY" => byday = Some(v.to_string()),
            _ => {}
        }
    }
    let dow_expr = match byday.as_deref().and_then(parse_rrule_byday) {
        Some(expr) => expr,
        None if byday.is_some() => return None,
        None => "*".to_string(),
    };
    match freq.as_str() {
        "MINUTELY" => {
            let step = interval.unwrap_or(1).clamp(1, 59);
            if step == 1 {
                Some(format!("* * * * {dow_expr}"))
            } else {
                Some(format!("*/{step} * * * {dow_expr}"))
            }
        }
        "HOURLY" => {
            let m = minute.unwrap_or(0).min(59);
            let step = interval.unwrap_or(1).clamp(1, 23);
            if step == 1 {
                Some(format!("{m} * * * {dow_expr}"))
            } else {
                Some(format!("{m} */{step} * * {dow_expr}"))
            }
        }
        "DAILY" => {
            let h = hour.unwrap_or(9).min(23);
            let m = minute.unwrap_or(0).min(59);
            Some(format!("{m} {h} * * {dow_expr}"))
        }
        "WEEKLY" => {
            let h = hour.unwrap_or(9).min(23);
            let m = minute.unwrap_or(0).min(59);
            let dow = if dow_expr == "*" { "1".to_string() } else { dow_expr };
            Some(format!("{m} {h} * * {dow}"))
        }
        _ => None,
    }
}

fn parse_rrule_byday(raw: &str) -> Option<String> {
    let mut days: Vec<u32> = Vec::new();
    for token in raw.split(',') {
        let code = token.trim().to_uppercase();
        let d = match code.as_str() {
            "SU" => 0,
            "MO" => 1,
            "TU" => 2,
            "WE" => 3,
            "TH" => 4,
            "FR" => 5,
            "SA" => 6,
            _ => return None,
        };
        if !days.contains(&d) {
            days.push(d);
        }
    }
    if days.is_empty() {
        return None;
    }
    days.sort_unstable();
    if days == [1, 2, 3, 4, 5] {
        return Some("1-5".to_string());
    }
    if days == [0, 1, 2, 3, 4, 5, 6] {
        return Some("*".to_string());
    }
    Some(
        days.into_iter()
            .map(|d| d.to_string())
            .collect::<Vec<_>>()
            .join(","),
    )
}

pub fn cron_matches_now(expr: &str, dt: &DateTime<Local>) -> bool {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    if fields.len() != 5 {
        return false;
    }
    let dow = dt.weekday().num_days_from_sunday();
    field_matches(fields[0], dt.minute())
        && field_matches(fields[1], dt.hour())
        && field_matches(fields[2], dt.day())
        && field_matches(fields[3], dt.month())
        && field_matches_dow(fields[4], dow)
}

fn field_matches_dow(field: &str, sunday_zero_dow: u32) -> bool {
    if field_matches(field, sunday_zero_dow) {
        return true;
    }
    // Standard cron alias: 7 also means Sunday (0).
    sunday_zero_dow == 0 && field_matches(field, 7)
}

fn field_matches(field: &str, value: u32) -> bool {
    for part in field.split(',') {
        let p = part.trim();
        if p == "*" {
            return true;
        }
        if let Some(step_str) = p.strip_prefix("*/") {
            if let Ok(step) = step_str.parse::<u32>() {
                if step > 0 && value % step == 0 {
                    return true;
                }
            }
        } else if let Some((a, b)) = p.split_once('-') {
            if let (Ok(start), Ok(end)) = (a.parse::<u32>(), b.parse::<u32>()) {
                if value >= start && value <= end {
                    return true;
                }
            }
        } else if let Ok(exact) = p.parse::<u32>() {
            if value == exact {
                return true;
            }
        }
    }
    false
}

fn emit_sse(tx: &broadcast::Sender<String>, event_type: &str, payload: serde_json::Value) {
    let _ = tx.send(json!({"type": event_type, "data": payload}).to_string());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_codex_rrule_to_cron() {
        assert_eq!(
            rrule_to_cron("FREQ=DAILY;BYHOUR=6;BYMINUTE=15;BYSECOND=0"),
            Some("15 6 * * *".to_string())
        );
        assert_eq!(
            rrule_to_cron("FREQ=DAILY;BYHOUR=9;BYMINUTE=0;BYSECOND=0"),
            Some("0 9 * * *".to_string())
        );
        assert_eq!(
            rrule_to_cron("FREQ=MINUTELY;INTERVAL=15"),
            Some("*/15 * * * *".to_string())
        );
        assert_eq!(
            rrule_to_cron("FREQ=MINUTELY"),
            Some("* * * * *".to_string())
        );
        assert_eq!(
            rrule_to_cron("FREQ=HOURLY;BYMINUTE=20;INTERVAL=2"),
            Some("20 */2 * * *".to_string())
        );
        assert_eq!(
            rrule_to_cron("FREQ=WEEKLY;BYHOUR=7;BYMINUTE=30;BYDAY=MO,TU,WE,TH,FR"),
            Some("30 7 * * 1-5".to_string())
        );
        assert_eq!(
            rrule_to_cron("FREQ=WEEKLY;BYHOUR=10;BYMINUTE=0;BYDAY=SU,WE,FR"),
            Some("0 10 * * 0,3,5".to_string())
        );
    }

    #[test]
    fn cron_field_matching_works() {
        assert!(field_matches("*/15", 30));
        assert!(!field_matches("*/15", 14));
        assert!(field_matches("1-5", 3));
        assert!(field_matches("6,12,18", 12));
        // Sunday alias: both 0 and 7 match Sunday (num_days_from_sunday() == 0).
        assert!(field_matches_dow("0", 0));
        assert!(field_matches_dow("7", 0));
        assert!(!field_matches_dow("7", 1));
    }

    #[test]
    fn persistent_scheduled_minute_dedupe_blocks_restart_double_fire_and_overlap() {
        let dir = std::env::temp_dir().join(format!("equinox_sched_dedupe_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("test.db");
        let db = Db::open(&db_path).unwrap();

        let task = create_task(
            &db,
            CreateTaskReq {
                name: "Prep daily".into(),
                description: String::new(),
                tier: "t0_script".into(),
                provider: "script".into(),
                escalate_provider: None,
                schedule: "0 9 * * *".into(),
                enabled: true,
                notify_policy: "failed_only".into(),
                command: Some("echo ok".into()),
                prompt: None,
                repo_path: None,
            },
        )
        .unwrap();

        // First daemon claims 09:00 local (12:00 UTC).
        assert!(db
            .try_claim_scheduled_minute(&task.id, "2026-12-21 09:00 -0300", "2026-12-21T12:00")
            .unwrap());
        // Simulated daemon restart mid-minute: re-open SQLite DB and try claiming same minute.
        drop(db);
        let db2 = Db::open(&db_path).unwrap();
        assert!(!db2
            .try_claim_scheduled_minute(&task.id, "2026-12-21 09:00 -0300", "2026-12-21T12:00")
            .unwrap());

        // Next minute succeeds when nothing is running.
        assert!(db2
            .try_claim_scheduled_minute(&task.id, "2026-12-21 09:01 -0300", "2026-12-21T12:01")
            .unwrap());

        // An active `'running'` run blocks overlapping cron ticks in subsequent minutes.
        db2.insert_task_run(&TaskRun {
            id: "run_active_1".into(),
            task_id: task.id.clone(),
            tier_used: "t0_script".into(),
            provider_used: "script".into(),
            status: "running".into(),
            escalated: false,
            silent: false,
            output: String::new(),
            local_tokens: 0,
            frontier_tokens_saved: 0,
            duration_ms: 0,
            started_at: "2026-12-21T12:01:05+00:00".into(),
            finished_at: None,
        })
        .unwrap();
        assert!(!db2
            .try_claim_scheduled_minute(&task.id, "2026-12-21 09:02 -0300", "2026-12-21T12:02")
            .unwrap());

        // Even after run finishes, an existing run started in 12:03 UTC blocks a second fire in 12:03.
        db2.update_task_run(&TaskRun {
            id: "run_active_1".into(),
            task_id: task.id.clone(),
            tier_used: "t0_script".into(),
            provider_used: "script".into(),
            status: "succeeded".into(),
            escalated: false,
            silent: true,
            output: "ok".into(),
            local_tokens: 0,
            frontier_tokens_saved: 8000,
            duration_ms: 100,
            started_at: "2026-12-21T12:01:05+00:00".into(),
            finished_at: Some("2026-12-21T12:01:06+00:00".into()),
        })
        .unwrap();
        db2.insert_task_run(&TaskRun {
            id: "run_same_min".into(),
            task_id: task.id.clone(),
            tier_used: "t0_script".into(),
            provider_used: "script".into(),
            status: "succeeded".into(),
            escalated: false,
            silent: true,
            output: "ok".into(),
            local_tokens: 0,
            frontier_tokens_saved: 8000,
            duration_ms: 100,
            started_at: "2026-12-21T12:03:06+00:00".into(),
            finished_at: Some("2026-12-21T12:03:08+00:00".into()),
        })
        .unwrap();
        assert!(!db2
            .try_claim_scheduled_minute(&task.id, "2026-12-21 09:03 -0300", "2026-12-21T12:03")
            .unwrap());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reap_orphaned_task_runs_reaps_dead_pid_and_preserves_live_pid() {
        let dir = std::env::temp_dir().join(format!("equinox_sched_reap_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("test.db")).unwrap();

        let make_task = |name: &str| {
            create_task(
                &db,
                CreateTaskReq {
                    name: name.into(),
                    description: String::new(),
                    tier: "t0_script".into(),
                    provider: "script".into(),
                    escalate_provider: None,
                    schedule: "manual".into(),
                    enabled: true,
                    notify_policy: "failed_only".into(),
                    command: Some("echo ok".into()),
                    prompt: None,
                    repo_path: None,
                },
            )
            .unwrap()
        };
        let t_dead = make_task("dead_owner");
        let t_live = make_task("live_owner");
        let t_legacy = make_task("legacy_stale");

        let mk_run = |id: &str, tid: &str, started_at: &str| TaskRun {
            id: id.into(),
            task_id: tid.into(),
            tier_used: "t0_script".into(),
            provider_used: "script".into(),
            status: "running".into(),
            escalated: false,
            silent: false,
            output: String::new(),
            local_tokens: 0,
            frontier_tokens_saved: 0,
            duration_ms: 0,
            started_at: started_at.into(),
            finished_at: None,
        };

        let now_iso = Utc::now().to_rfc3339();
        let stale_iso = (Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
        // Guaranteed dead PID (non-existent on Windows/Linux).
        db.insert_task_run_with_pid(&mk_run("run_dead", &t_dead.id, &now_iso), Some(999_999_999))
            .unwrap();
        // Current live process PID must NEVER be reaped.
        db.insert_task_run_with_pid(
            &mk_run("run_live", &t_live.id, &now_iso),
            Some(std::process::id() as i64),
        )
        .unwrap();
        // Legacy row (no owner_pid) older than 180s should be reaped.
        db.insert_task_run_with_pid(&mk_run("run_legacy", &t_legacy.id, &stale_iso), None)
            .unwrap();

        let reaped = db.reap_orphaned_task_runs().unwrap();
        assert_eq!(reaped, 2);

        let r_dead = db.list_task_runs(Some(&t_dead.id), 5).unwrap();
        assert_eq!(r_dead[0].status, "failed");
        assert!(r_dead[0].finished_at.is_some());
        assert_eq!(
            db.get_task(&t_dead.id).unwrap().unwrap().last_status.as_deref(),
            Some("failed")
        );

        let r_live = db.list_task_runs(Some(&t_live.id), 5).unwrap();
        assert_eq!(r_live[0].status, "running");
        assert!(r_live[0].finished_at.is_none());

        let r_legacy = db.list_task_runs(Some(&t_legacy.id), 5).unwrap();
        assert_eq!(r_legacy[0].status, "failed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_external_tasks_enriches_metadata_and_preserves_user_edits() {
        let dir = std::env::temp_dir().join(format!("equinox_sched_import_{}", Uuid::new_v4()));
        let home = dir.join("home");
        let cfg_dir = dir.join("appdata");
        let db = Db::open(&dir.join("test.db")).unwrap();

        // 1. Claude skill + scheduled-tasks.json metadata
        let skill_dir = home.join(".claude").join("scheduled-tasks").join("maestro-tick");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: maestro-tick\ndescription: Growth tick\n---\nClassify daily growth items.\n",
        )
        .unwrap();
        let claude_sched_dir = cfg_dir
            .join("Claude")
            .join("claude-code-sessions")
            .join("org1")
            .join("ws1");
        std::fs::create_dir_all(&claude_sched_dir).unwrap();
        std::fs::write(
            claude_sched_dir.join("scheduled-tasks.json"),
            r#"{"scheduledTasks":[{"id":"maestro-tick","displayName":"Maestro · tick diário","cronExpression":"30 7 * * 1-5","cwd":"D:\\Dev\\outfight\\maestro","enabled":true}]}"#,
        )
        .unwrap();

        // 2. Codex automation with MINUTELY INTERVAL=15, cwds, and PAUSED status
        let codex_dir = home.join(".codex").join("automations").join("abcd1234-5678");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(
            codex_dir.join("automation.toml"),
            r#"
id = "abcd1234-5678-90ef"
name = "DIVISA Lote"
status = "PAUSED"
rrule = "FREQ=MINUTELY;INTERVAL=15"
cwds = ["D:\\Dev\\games\\Hearthbar"]
prompt = "Checar continuidade"
"#,
        )
        .unwrap();

        let first = import_external_tasks_from_dirs(&db, &home, Some(&cfg_dir)).unwrap();
        assert_eq!(first.imported, 2);
        assert_eq!(first.synced, 0);

        let claude_t = db.get_task("imp_claude_maestro-tick").unwrap().unwrap();
        assert_eq!(claude_t.name, "Maestro · tick diário");
        assert_eq!(claude_t.schedule, "30 7 * * 1-5");
        assert_eq!(claude_t.repo_path.as_deref(), Some("D:\\Dev\\outfight\\maestro"));
        assert!(!claude_t.enabled);

        let codex_t = db.get_task("imp_codex_abcd1234-567").unwrap().unwrap();
        assert_eq!(codex_t.schedule, "*/15 * * * *");
        assert_eq!(codex_t.repo_path.as_deref(), Some("D:\\Dev\\games\\Hearthbar"));
        assert!(codex_t.description.contains("[Pausada no Codex]"));

        // User enables and customizes the imported Claude task.
        db.set_task_enabled(&claude_t.id, true).unwrap();
        db.update_task_details(
            &claude_t.id,
            "Meu Maestro custom",
            "45 8 * * 1-5",
            "failed_only",
            "t3_frontier",
            "claude",
            Some(None),
            None,
            Some("Prompt customizado"),
            Some("D:\\Dev\\custom"),
        )
        .unwrap();

        // Re-importing MUST NOT wipe enabled=true, custom tier, schedule, name, or prompt!
        let second = import_external_tasks_from_dirs(&db, &home, Some(&cfg_dir)).unwrap();
        assert_eq!(second.imported, 0);
        assert_eq!(second.synced, 2);

        let preserved = db.get_task(&claude_t.id).unwrap().unwrap();
        assert!(preserved.enabled);
        assert_eq!(preserved.name, "Meu Maestro custom");
        assert_eq!(preserved.tier, "t3_frontier");
        assert_eq!(preserved.provider, "claude");
        assert_eq!(preserved.schedule, "45 8 * * 1-5");
        assert_eq!(preserved.prompt.as_deref(), Some("Prompt customizado"));
        assert_eq!(preserved.repo_path.as_deref(), Some("D:\\Dev\\custom"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn resolve_local_automation_lane_uses_warm_magnitude_instead_of_skipping() {
        let dir = std::env::temp_dir().join(format!("equinox_sched_mag_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let lock_path = dir.join("gpu_residency.lock");
        let state_path = dir.join("gpu_residency.lock.state.json");
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        std::fs::write(
            &state_path,
            serde_json::json!({
                "version": 2,
                "lane": "magnitude",
                "last_magnitude_used_unix_secs": now_secs,
                "state_revision": 1
            })
            .to_string(),
        )
        .unwrap();

        let mut cfg = EquinoxConfig::default();
        cfg.local_engine.endpoint = "http://127.0.0.1:11434/v1".into();
        cfg.local_engine.model = "granite4:tiny-h".into();
        cfg.local_engine.coder_endpoint = Some("http://127.0.0.1:10100/inference/v1".into());
        cfg.local_engine.coder_model = Some("qwen4-35b".into());
        cfg.local_engine.coder_backend = Some("magnitude".into());

        let engine = LocalEngineManager::new(&cfg.local_engine).with_ipc_lock_path(lock_path.clone());
        let resolved = resolve_local_automation_lane(&cfg, &engine, false)
            .await
            .expect("warm Magnitude coder lane should be reused instead of skipping");
        assert_eq!(resolved.endpoint, "http://127.0.0.1:10100/inference/v1");
        assert_eq!(resolved.model, "qwen4-35b");

        // When no Magnitude coder lane is configured, scheduled runs still defer to protect external Magnitude VRAM.
        let mut ollama_only_cfg = EquinoxConfig::default();
        ollama_only_cfg.local_engine.endpoint = "http://127.0.0.1:11434/v1".into();
        ollama_only_cfg.local_engine.coder_endpoint = None;
        ollama_only_cfg.local_engine.coder_model = None;
        ollama_only_cfg.local_engine.coder_backend = None;
        let err = resolve_local_automation_lane(&ollama_only_cfg, &engine, false)
            .await
            .expect_err("without Magnitude coder lane, scheduled run should defer to preserve VRAM");
        assert!(err.contains("Magnitude"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
