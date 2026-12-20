use crate::brain;
use crate::config::EquinoxConfig;
use crate::db::{Db, ScheduledTask, TaskRun};
use crate::llm::LocalEngineManager;
use crate::notify;
use crate::providers;
use crate::worker;
use anyhow::{Result, anyhow};
use chrono::{DateTime, Datelike, Local, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::Path;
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
    pub tasks: Vec<ScheduledTask>,
}

/// Non-destructive discovery & import of existing Claude Code scheduled tasks & Codex automations.
/// Imported tasks start with `enabled = false` so Equinox never double-fires alongside Claude/Codex.
pub fn import_external_tasks(db: &Db) -> Result<ImportSummary> {
    let mut imported_tasks = Vec::new();
    let Some(home) = dirs::home_dir() else {
        return Ok(ImportSummary {
            imported: 0,
            tasks: vec![],
        });
    };
    let now = Utc::now().to_rfc3339();

    // 1. Claude Code scheduled tasks: ~/.claude/scheduled-tasks/<slug>/SKILL.md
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
                    let (name, desc, body) = parse_skill_markdown(&raw, &slug);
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
                        schedule: "manual".to_string(),
                        rrule_raw: None,
                        enabled: false,
                        notify_policy: "always".to_string(),
                        command: None,
                        prompt: Some(body),
                        repo_path: None,
                        last_run_at: None,
                        last_status: None,
                        created_at: now.clone(),
                        updated_at: now.clone(),
                    };
                    if db.upsert_task(&task).is_ok() {
                        imported_tasks.push(task);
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
                        let task = ScheduledTask {
                            id,
                            name: name.clone(),
                            description: format!("Imported from Codex automation ({cid})"),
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
                            repo_path: None,
                            last_run_at: None,
                            last_status: None,
                            created_at: now.clone(),
                            updated_at: now.clone(),
                        };
                        if db.upsert_task(&task).is_ok() {
                            imported_tasks.push(task);
                        }
                    }
                }
            }
        }
    }

    if !imported_tasks.is_empty() {
        let _ = db.log_event(
            "task_run",
            "equinox",
            &format!("{} rotinas importadas do Claude/Codex", imported_tasks.len()),
            "Começam pausadas no Equinox para nunca duplicar agendamentos ativos.",
            0,
            0,
        );
    }

    Ok(ImportSummary {
        imported: imported_tasks.len(),
        tasks: imported_tasks,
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
            let (ok, out) = worker::run_shell_in_dir(&work_dir, cmd);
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
                match run_provider_prompt(&db, &cfg, &engine, esc, &esc_prompt, task.repo_path.as_deref()).await {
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
            if !is_manual && engine.should_defer_background_ollama().await {
                run.status = "skipped".to_string();
                run.provider_used = "local".to_string();
                run.output = "Adiado para preservar o modelo Magnitude carregado na VRAM.".to_string();
                run.silent = true;
            } else {
                let prompt = task
                    .prompt
                    .as_deref()
                    .ok_or_else(|| anyhow!("T1 local task `{}` has no prompt", task.name))?;
                match run_provider_prompt(&db, &cfg, &engine, "local", prompt, task.repo_path.as_deref()).await {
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
        "t2_hybrid" => {
            if !is_manual && engine.should_defer_background_ollama().await {
                run.status = "skipped".to_string();
                run.provider_used = "local".to_string();
                run.output = "Adiado para preservar o modelo Magnitude carregado na VRAM.".to_string();
                run.silent = true;
            } else {
            let prompt = task
                .prompt
                .as_deref()
                .ok_or_else(|| anyhow!("T2 hybrid task `{}` has no prompt", task.name))?;
            let wrapped = format!(
                "Execute this routine task locally first. If you lack required tools/access or detect a critical failure requiring a frontier model, start your reply with `ESCALATE:` and summarize what you found.\n\n{prompt}"
            );
            let local_attempt =
                run_provider_prompt(&db, &cfg, &engine, "local", &wrapped, task.repo_path.as_deref()).await;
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
                        match run_provider_prompt(&db, &cfg, &engine, target, &esc_prompt, task.repo_path.as_deref()).await {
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
        _ => {
            // t3_frontier
            let prompt = task
                .prompt
                .as_deref()
                .ok_or_else(|| anyhow!("T3 frontier task `{}` has no prompt", task.name))?;
            match run_provider_prompt(&db, &cfg, &engine, &task.provider, prompt, task.repo_path.as_deref()).await {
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

async fn run_provider_prompt(
    db: &Db,
    cfg: &EquinoxConfig,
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
            .chat_loopback_only(&cfg.local_engine, &msgs, None, 0.2, 2048)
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
            let minute_key = now_local.format("%Y-%m-%d %H:%M").to_string();
            if minute_key == last_tick_minute {
                continue;
            }
            last_tick_minute = minute_key;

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

            if let Ok(tasks) = db.list_tasks() {
                for task in tasks.into_iter().filter(|t| t.enabled && t.schedule != "manual") {
                    if cron_matches_now(&task.schedule, &now_local) {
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
    let mut hour = 9u32;
    let mut minute = 0u32;
    let mut freq = "";
    for part in rrule.split(';') {
        let mut kv = part.splitn(2, '=');
        let k = kv.next()?.trim().to_uppercase();
        let v = kv.next()?.trim();
        match k.as_str() {
            "FREQ" => freq = v,
            "BYHOUR" => hour = v.parse().ok()?,
            "BYMINUTE" => minute = v.parse().ok()?,
            _ => {}
        }
    }
    match freq {
        "DAILY" => Some(format!("{minute} {hour} * * *")),
        "HOURLY" => Some(format!("{minute} * * * *")),
        _ => None,
    }
}

pub fn cron_matches_now(expr: &str, dt: &DateTime<Local>) -> bool {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    if fields.len() != 5 {
        return false;
    }
    field_matches(fields[0], dt.minute())
        && field_matches(fields[1], dt.hour())
        && field_matches(fields[2], dt.day())
        && field_matches(fields[3], dt.month())
        && field_matches(fields[4], dt.weekday().num_days_from_sunday())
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
    }

    #[test]
    fn cron_field_matching_works() {
        assert!(field_matches("*/15", 30));
        assert!(!field_matches("*/15", 14));
        assert!(field_matches("1-5", 3));
        assert!(field_matches("6,12,18", 12));
    }
}
