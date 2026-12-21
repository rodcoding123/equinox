use crate::config::EquinoxConfig;
use crate::db::Db;
use serde_json::{Value, json};
use std::io::Read;
use std::path::Path;
use std::time::Duration;
use sysinfo::System;

const MAX_STDIN_BYTES: usize = 4 * 1024 * 1024;
const SMALL_EDIT_MAX_LINES_MAXIMUM: usize = 8;
const SMALL_EDIT_MAX_LINES_BALANCED_TEST: usize = 10;
const SMALL_EDIT_MAX_LINES_BALANCED_CODE: usize = 25;
const SMALL_CREATE_MAX_LINES_BALANCED: usize = 35;
const FAILED_WO_COOLDOWN_SECS: i64 = 600;
const SMART_HINT_COOLDOWN_SECS: i64 = 180;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookProvider {
    Gemini,
    Claude,
    Codex,
}

impl HookProvider {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => Self::Claude,
            "codex" | "openai" => Self::Codex,
            _ => Self::Gemini,
        }
    }

    pub fn id(&self) -> &'static str {
        match self {
            Self::Gemini => "gemini",
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Gemini => "Antigravity / Gemini",
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
        }
    }
}

/// Codex R45 P2 #9 + R46 P2 #9: One logical file edit (possibly carrying both source and
/// destination aliases for a rename/move) with its exact changed-line count and exact
/// unmodified filename (preserving trailing whitespace on Unix!).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetFileEdit {
    pub aliases: Vec<String>,
    pub changed_lines: usize,
}

#[derive(Debug, Clone, Default)]
pub struct ToolInspection {
    pub tool_name: String,
    pub cwd: Option<String>,
    pub target_paths: Vec<String>,
    /// Codex R45 P2 #9 + R46 P2 #9: Per-file edit entries (with rename aliases grouped so a
    /// `*** Move to:` rename is NEVER double-counted, and structured filenames NEVER trimmed!).
    pub target_file_edits: Vec<TargetFileEdit>,
    pub changed_lines: usize,
    pub is_create_or_overwrite: bool,
    pub is_edit_tool: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreToolDecision {
    Allow,
    Deny {
        reason: String,
        primary_file: String,
        changed_lines: usize,
    },
}

#[derive(Debug, Clone)]
pub struct HookEnvSnapshot {
    pub local_endpoint_online: bool,
    pub local_model_on_disk: bool,
    pub available_ram_mb: u64,
    pub required_free_ram_mb: u64,
    pub recent_failed_wo: bool,
    /// True when editing an existing non-test file beyond this provider's current Adaptive level line cap
    pub any_large_existing_file: bool,
    /// Number of currently running/queued local GPU Work Orders in SQLite (prevents queue pile-up!)
    pub active_local_jobs: usize,
    /// Dynamic max files allowed for this (provider, local_model) from Adaptive Frontier (default 2)
    pub adaptive_max_files: usize,
    /// Dynamic max lines allowed for this (provider, local_model) from Adaptive Frontier (default 450)
    pub adaptive_max_lines: usize,
    /// Dynamic active level label (e.g. "L1", "L2")
    pub adaptive_level_code: String,
    /// False when user's Resource Budget Envelope paused local escalation
    pub within_resource_budget: bool,
}

/// Top-level CLI entrypoint for `equinox hook <event> --provider <gemini|claude|codex>`.
/// Always fails open (exit 0) on unexpected errors so it can NEVER lock the user out.
pub fn run_hook_cli(event: &str, provider_raw: &str) -> i32 {
    let provider = HookProvider::parse(provider_raw);
    let stdin_text = read_stdin_capped(MAX_STDIN_BYTES);
    let payload: Value = serde_json::from_str(&stdin_text).unwrap_or(Value::Null);
    let cfg = match EquinoxConfig::load_or_init() {
        Ok(c) => c,
        Err(_) => return emit_allow(&provider, event),
    };

    match event.trim().to_ascii_lowercase().as_str() {
        "pre-tool" | "pretooluse" | "pre_tool_use" => handle_pre_tool(&cfg, &provider, &payload),
        "pre-invocation" | "preinvocation" | "pre_invocation" => {
            handle_pre_invocation(&cfg, &provider, &payload)
        }
        "session-start" | "sessionstart" | "session_start" => {
            handle_session_start(&cfg, &provider)
        }
        "user-prompt" | "userpromptsubmit" | "user_prompt_submit" => {
            handle_user_prompt(&cfg, &provider, &payload)
        }
        _ => emit_allow(&provider, event),
    }
}

/// Builds strict protojson output for Antigravity `PreInvocation` (no unknown top-level keys!).
pub fn build_pre_invocation_output(provider: &HookProvider, msg: Option<&str>) -> Value {
    if matches!(provider, HookProvider::Gemini) {
        if let Some(text) = msg.map(str::trim).filter(|s| !s.is_empty()) {
            return json!({
                "injectSteps": [
                    { "systemMessage": { "systemMessage": text } }
                ]
            });
        }
    }
    json!({})
}

/// Fast (<1ms, disk-only) `PreInvocation` handler delivering urgent inbox and Economia Ativa whispers
/// directly into Antigravity's model context without discarding them in `PreToolUse`.
fn handle_pre_invocation(cfg: &EquinoxConfig, provider: &HookProvider, _payload: &Value) -> i32 {
    if !cfg.routing.enforce_hooks {
        println!("{{}}");
        return 0;
    }
    let msg = crate::master_relay::pop_urgent_inbox_whisper(provider.id())
        .or_else(|| crate::active_economy::pop_hook_whisper_for_provider(cfg, provider.id()));
    println!("{}", build_pre_invocation_output(provider, msg.as_deref()));
    0
}

fn read_stdin_capped(limit: usize) -> String {
    let mut buf = Vec::new();
    let stdin = std::io::stdin();
    let mut handle = stdin.lock().take(limit as u64);
    let _ = handle.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

fn handle_pre_tool(cfg: &EquinoxConfig, provider: &HookProvider, payload: &Value) -> i32 {
    // v3.0 RTK-style transparent CLI token filtering on Claude Code Bash calls (safe read/test/git allowlist)
    if cfg.routing.cli_filter_enabled && matches!(provider, HookProvider::Claude) {
        let tname = payload
            .get("tool_name")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if tname.eq_ignore_ascii_case("bash") {
            if let Some(cmd) = payload
                .get("tool_input")
                .and_then(|ti| ti.get("command"))
                .and_then(|v| v.as_str())
            {
                if crate::filter::should_auto_wrap_command(cmd) {
                    if let Ok(exe) = std::env::current_exe() {
                        let exe_s = exe.to_string_lossy().replace('\\', "/");
                        let wrapped = format!("\"{exe_s}\" filter --provider claude -- {cmd}");
                        let mut new_input = payload
                            .get("tool_input")
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        if let Some(obj) = new_input.as_object_mut() {
                            obj.insert("command".to_string(), json!(wrapped));
                        }
                        println!(
                            "{}",
                            json!({
                                "hookSpecificOutput": {
                                    "hookEventName": "PreToolUse",
                                    "permissionDecision": "allow",
                                    "updatedInput": new_input
                                }
                            })
                        );
                        return 0;
                    }
                }
            }
        }
    }

    let inspection = parse_tool_inspection(provider, payload);
    if !inspection.is_edit_tool {
        // Antigravity delivers whispers strictly via `PreInvocation`; never consume/discard them here.
        if !matches!(provider, HookProvider::Gemini) {
            // 0) Highest priority (<0.2ms): Active Inbox mid-turn injection when a sibling AI (Codex/Claude/Gemini) sent an unread mission or file lock!
            if let Some(urgent) = crate::master_relay::pop_urgent_inbox_whisper(provider.id()) {
                return emit_allow_with_whisper(provider, &urgent);
            }
            // 1) Contextual non-blocking local-GPU hint on Claude Read (large files >450L) or paid Agent spawns
            if let Some(hint) = maybe_pop_smart_tool_whisper(cfg, provider, payload) {
                return emit_allow_with_whisper(provider, &hint);
            }
            // 2) Non-blocking Economia Ativa whisper: when local GPU is idle while Claude/Codex are
            // actively reading/running commands, gently ask for 1 offload slice (rate-limited <=1x/cooldown).
            if let Some(whisper) = crate::active_economy::pop_hook_whisper_for_provider(cfg, provider.id()) {
                return emit_allow_with_whisper(provider, &whisper);
            }
        }
        return emit_allow(provider, "pre-tool");
    }

    let db = Db::open(&EquinoxConfig::db_path()).ok();
    let env = probe_hook_env(cfg, provider, db.as_ref(), &inspection);
    let decision = evaluate_pre_tool(cfg, provider, &inspection, &env);

    match decision {
        PreToolDecision::Allow => {
            // Automatic Rework Detector (<1ms): if frontier directly edits a file touched by a
            // recent local worker for this same provider, charge the honest rework cost into Adaptive ROI!
            if let Some(db) = db.as_ref() {
                let _ = crate::adaptive::record_possible_rework_in_repo_with_edits(
                    db,
                    cfg,
                    provider.id(),
                    inspection.cwd.as_deref().map(Path::new),
                    &inspection.target_file_edits,
                    &inspection.target_paths,
                    inspection.changed_lines,
                );
            }
            if !matches!(provider, HookProvider::Gemini) {
                if let Some(whisper) = crate::active_economy::pop_hook_whisper_for_provider(cfg, provider.id()) {
                    return emit_allow_with_whisper(provider, &whisper);
                }
            }
            emit_allow(provider, "pre-tool")
        }
        PreToolDecision::Deny {
            reason,
            primary_file,
            changed_lines,
        } => {
            if let Some(db) = db.as_ref() {
                let basename = Path::new(&primary_file)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&primary_file);
                let mode_label = if cfg.routing.offload_mode == "maximum" {
                    "Economia Máxima"
                } else {
                    "Equilibrado"
                };
                let _ = db.log_event(
                    "hook",
                    provider.id(),
                    &format!(
                        "Hook redirecionou {} ({} linhas) → PC local",
                        basename, changed_lines
                    ),
                    &format!(
                        "{} tentou chamar `{}` em `{}` ({mode_label}). Redirecionado para `equinox_offload_task`.",
                        provider.label(),
                        inspection.tool_name,
                        primary_file
                    ),
                    0,
                    0,
                );
            }
            emit_deny(provider, &reason)
        }
    }
}

fn handle_session_start(cfg: &EquinoxConfig, provider: &HookProvider) -> i32 {
    if !cfg.routing.enforce_hooks {
        return 0;
    }
    let db = Db::open(&EquinoxConfig::db_path()).ok();
    let ready_handoffs = db
        .as_ref()
        .and_then(|d| d.count_ready_handoffs().ok())
        .unwrap_or(0);
    let adaptive_line = db
        .as_ref()
        .map(|d| format!(" {}", crate::adaptive::build_provider_directive(d, cfg, provider.id())))
        .unwrap_or_default();

    let msg = format!(
        "{}{adaptive_line}",
        build_session_start_message(cfg, ready_handoffs)
    );
    match provider {
        HookProvider::Gemini => {
            println!(
                "{}",
                json!({
                    "injectSteps": [
                        { "systemMessage": { "systemMessage": msg } }
                    ]
                })
            );
        }
        HookProvider::Claude | HookProvider::Codex => {
            println!(
                "{}",
                json!({
                    "hookSpecificOutput": {
                        "hookEventName": "SessionStart",
                        "additionalContext": msg
                    }
                })
            );
        }
    }
    0
}

fn handle_user_prompt(cfg: &EquinoxConfig, provider: &HookProvider, payload: &Value) -> i32 {
    if !cfg.routing.enforce_hooks {
        return 0;
    }
    let prompt_text = payload
        .get("prompt")
        .or_else(|| payload.get("user_prompt"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    // Skip tiny greetings / trivial acknowledgements
    if prompt_text.trim().len() < 16 {
        return 0;
    }
    let urgent = crate::master_relay::pop_urgent_inbox_whisper(provider.id());
    let whisper = crate::active_economy::pop_hook_whisper_for_provider(cfg, provider.id());
    if cfg.routing.offload_mode != "maximum" && whisper.is_none() && urgent.is_none() {
        return 0;
    }
    let adaptive_line = Db::open(&EquinoxConfig::db_path())
        .ok()
        .map(|d| crate::adaptive::build_provider_directive(&d, cfg, provider.id()))
        .unwrap_or_else(|| {
            "Para micro-fatias (1–2 arquivos <=450 linhas, testes/i18n/helpers), delegue 1 por vez via `equinox_offload_task(wait=true)` (omita `use_worktree`).".to_string()
        });
    let urgent_prefix = urgent.map(|u| format!("{u}\n\n")).unwrap_or_default();
    let whisper_suffix = whisper
        .map(|w| format!("\n{w}"))
        .unwrap_or_default();
    let msg = format!(
        "{urgent_prefix}[Equinox Hub — Economia Adaptativa] {adaptive_line} Delegue 1 por vez via `equinox_offload_task(wait=true)` (omita `use_worktree`); NUNCA empilhe workers nem agende timers.{whisper_suffix}"
    );
    match provider {
        HookProvider::Gemini => {
            // Antigravity uses SessionStart + PreToolUse; keep noop here
        }
        HookProvider::Claude | HookProvider::Codex => {
            println!(
                "{}",
                json!({
                    "hookSpecificOutput": {
                        "hookEventName": "UserPromptSubmit",
                        "additionalContext": msg
                    }
                })
            );
        }
    }
    0
}

pub fn build_session_start_message(cfg: &EquinoxConfig, ready_handoffs: usize) -> String {
    let mode_desc = if cfg.routing.offload_mode == "maximum" {
        "Modo Economia Máxima (PreToolUse bloqueia edições diretas >=8 linhas em código/testes e redireciona para `equinox_offload_task`)"
    } else {
        "Modo Equilibrado (PreToolUse redireciona testes >=10 linhas e criações >=35 linhas para `equinox_offload_task`)"
    };
    let handoff_note = if ready_handoffs > 0 {
        format!(
            " Há {} passagem(ns) de bastão pendente(s) de outra IA — chame `equinox_resume_handoff` ou `equinox_get_context` no Turno 1.",
            ready_handoffs
        )
    } else {
        " Chame `equinox_get_context` no Turno 1 para herdar memória e decisões compartilhadas."
            .to_string()
    };
    format!(
        "[Equinox Hub Ativo] {mode_desc}. Modelo coder local configurado: `{}`.{handoff_note}",
        cfg.local_engine.coder_model_name()
    )
}

fn emit_allow_with_whisper(provider: &HookProvider, whisper: &str) -> i32 {
    match provider {
        HookProvider::Gemini => {
            // Antigravity PreToolUse protojson is strict — keep clean allow here (whispers go via inbox/SessionStart)
            println!("{}", json!({ "decision": "allow" }));
        }
        HookProvider::Claude | HookProvider::Codex => {
            println!(
                "{}",
                json!({
                    "hookSpecificOutput": {
                        "hookEventName": "PreToolUse",
                        "permissionDecision": "allow",
                        "additionalContext": whisper
                    }
                })
            );
        }
    }
    0
}

fn emit_allow(provider: &HookProvider, event: &str) -> i32 {
    if event.starts_with("pre") {
        match provider {
            HookProvider::Gemini => {
                println!("{}", json!({ "decision": "allow" }));
            }
            HookProvider::Claude => {
                println!("{{}}");
            }
            HookProvider::Codex => {
                // Empty stdout + exit 0 allows cleanly in Codex
            }
        }
    }
    0
}

fn emit_deny(provider: &HookProvider, reason: &str) -> i32 {
    match provider {
        HookProvider::Gemini => {
            // Strict Antigravity protojson schema — only recognized keys!
            println!(
                "{}",
                json!({
                    "decision": "deny",
                    "reason": reason
                })
            );
            0
        }
        HookProvider::Claude => {
            // Official Claude Code PreToolUse structured deny (exit 0 + hookSpecificOutput)
            println!(
                "{}",
                json!({
                    "hookSpecificOutput": {
                        "hookEventName": "PreToolUse",
                        "permissionDecision": "deny",
                        "permissionDecisionReason": reason
                    }
                })
            );
            0
        }
        HookProvider::Codex => {
            // Codex universal hard-block: exit 2 with actionable guidance on stderr
            eprintln!("{reason}");
            2
        }
    }
}

/// Parses stdin JSON payload across Antigravity (`toolCall`), Claude Code (`tool_name`/`tool_input`),
/// and Codex (`tool_name`/`tool_input`, including `apply_patch` and `Bash` inline file writes).
pub fn parse_tool_inspection(provider: &HookProvider, payload: &Value) -> ToolInspection {
    let cwd = payload
        .get("cwd")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| {
            payload
                .get("workspacePaths")
                .and_then(|v| v.as_array())
                .and_then(|arr| arr.first())
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        });

    // Antigravity sends camelCase `toolCall: { name, args }`; Claude & Codex send `tool_name` + `tool_input`
    let (tool_name, args) = if let Some(tc) = payload.get("toolCall") {
        (
            tc.get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            tc.get("args").unwrap_or(&Value::Null),
        )
    } else {
        (
            payload
                .get("tool_name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            payload.get("tool_input").unwrap_or(&Value::Null),
        )
    };

    let lower = tool_name.trim().to_ascii_lowercase();
    let mut out = ToolInspection {
        tool_name: tool_name.clone(),
        cwd,
        target_paths: Vec::new(),
        target_file_edits: Vec::new(),
        changed_lines: 0,
        is_create_or_overwrite: false,
        is_edit_tool: false,
    };

    match lower.as_str() {
        // Antigravity write_file / write_to_file / Claude Write / Codex Write
        "write_file" | "write_to_file" | "write" | "create_file" => {
            out.is_edit_tool = true;
            out.is_create_or_overwrite = true;
            if let Some(content) = first_str(args, &["Content", "content", "CodeContent"]) {
                out.changed_lines = count_lines(content);
            }
            if let Some(p) = first_str(args, &["Path", "file_path", "path", "TargetFile"]) {
                out.target_paths.push(p.to_string());
                record_target_file_edit(&mut out.target_file_edits, &[p.to_string()], out.changed_lines);
            }
        }
        // Antigravity edit_file / Claude Edit / MultiEdit
        "edit_file" | "edit" | "multiedit" | "multi_edit" | "replace_file_content"
        | "multi_replace_file_content" => {
            out.is_edit_tool = true;
            let top_path = first_str(args, &["Path", "file_path", "path", "TargetFile"]);
            if let Some(p) = top_path {
                out.target_paths.push(p.to_string());
            }
            // Single edit pair
            let target = first_str(args, &["Target", "old_string", "TargetContent"]);
            let replacement =
                first_str(args, &["Replacement", "new_string", "ReplacementContent"]);
            if target.is_some() || replacement.is_some() {
                let t_lines = target.map(count_lines).unwrap_or(0);
                let r_lines = replacement.map(count_lines).unwrap_or(0);
                let delta = t_lines.max(r_lines);
                out.changed_lines += delta;
                if let Some(p) = top_path {
                    record_target_file_edit(&mut out.target_file_edits, &[p.to_string()], delta);
                }
            }
            // Batch edits (`Edits` in Antigravity, `edits` in Claude MultiEdit, `ReplacementChunks`)
            for key in ["Edits", "edits", "ReplacementChunks"] {
                if let Some(arr) = args.get(key).and_then(|v| v.as_array()) {
                    for item in arr {
                        let t_lines = first_str(item, &["Target", "old_string", "TargetContent"])
                            .map(count_lines)
                            .unwrap_or(0);
                        let r_lines = first_str(
                            item,
                            &["Replacement", "new_string", "ReplacementContent"],
                        )
                        .map(count_lines)
                        .unwrap_or(0);
                        let delta = t_lines.max(r_lines);
                        out.changed_lines += delta;
                        let item_path = first_str(item, &["Path", "file_path", "path", "TargetFile"])
                            .or(top_path);
                        if let Some(p) = item_path {
                            if !out.target_paths.iter().any(|existing| existing == p) {
                                out.target_paths.push(p.to_string());
                            }
                            record_target_file_edit(&mut out.target_file_edits, &[p.to_string()], delta);
                        }
                    }
                }
            }
        }
        // Codex `apply_patch`
        "apply_patch" | "applypatch" => {
            out.is_edit_tool = true;
            let patch_text = if let Some(s) = args.as_str() {
                Some(s)
            } else {
                first_str(args, &["patch", "input", "raw", "diff", "content"])
            };
            if let Some(patch) = patch_text {
                parse_apply_patch_into(patch, &mut out);
            }
        }
        // Codex `Bash` / `exec_command` / `shell_command` / `exec`: ONLY intercept clear inline file writes!
        "bash" | "exec_command" | "shell_command" | "exec" if *provider == HookProvider::Codex => {
            let cmd = if let Some(s) = args.as_str() {
                Some(s)
            } else {
                first_str(args, &["command", "cmd", "script", "input"])
            };
            if let Some(cmd_str) = cmd {
                inspect_codex_bash_write(cmd_str, &mut out);
            }
        }
        _ => {}
    }

    out
}

fn record_target_file_edit(entries: &mut Vec<TargetFileEdit>, aliases: &[String], lines: usize) {
    // Codex R46 P2 #9: Preserve exact filenames verbatim (NEVER `.trim()`, which aliases
    // distinct Unix filenames like `"a.rs "` with `"a.rs"`!) and group rename aliases into a
    // single logical edit so `*** Move to:` is NEVER double-counted!
    let mut clean_aliases: Vec<String> = Vec::with_capacity(aliases.len());
    for a in aliases {
        if !a.is_empty() && !clean_aliases.iter().any(|existing| existing == a) {
            clean_aliases.push(a.clone());
        }
    }
    if clean_aliases.is_empty() {
        return;
    }
    if clean_aliases.len() == 1 {
        let single = &clean_aliases[0];
        if let Some(existing) = entries
            .iter_mut()
            .find(|e| e.aliases.len() == 1 && &e.aliases[0] == single)
        {
            existing.changed_lines = existing.changed_lines.saturating_add(lines);
            return;
        }
    }
    entries.push(TargetFileEdit {
        aliases: clean_aliases,
        changed_lines: lines,
    });
}

fn parse_apply_patch_header_path<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(prefix)?;
    // `apply_patch` headers format as `*** Update File: <path>` with a single leading separator
    // space; preserve any intentional trailing whitespace in Unix filenames verbatim!
    let path = rest.strip_prefix(' ').unwrap_or(rest);
    if path.is_empty() {
        None
    } else {
        Some(path)
    }
}

fn parse_apply_patch_into(patch: &str, out: &mut ToolInspection) {
    let mut changed = 0usize;
    let mut current_paths: Vec<String> = Vec::new();
    let mut current_changed = 0usize;
    let flush_current = |paths: &mut Vec<String>, lines: &mut usize, out: &mut ToolInspection| {
        if !paths.is_empty() {
            record_target_file_edit(&mut out.target_file_edits, paths, *lines);
            paths.clear();
        }
        *lines = 0;
    };
    for line in patch.lines() {
        if let Some(path) = parse_apply_patch_header_path(line, "*** Add File:") {
            flush_current(&mut current_paths, &mut current_changed, out);
            out.target_paths.push(path.to_string());
            current_paths.push(path.to_string());
            out.is_create_or_overwrite = true;
        } else if let Some(path) = parse_apply_patch_header_path(line, "*** Update File:") {
            flush_current(&mut current_paths, &mut current_changed, out);
            out.target_paths.push(path.to_string());
            current_paths.push(path.to_string());
        } else if let Some(path) = parse_apply_patch_header_path(line, "*** Delete File:") {
            flush_current(&mut current_paths, &mut current_changed, out);
            out.target_paths.push(path.to_string());
            current_paths.push(path.to_string());
        } else if let Some(path) = parse_apply_patch_header_path(line, "*** Move to:") {
            if !out.target_paths.iter().any(|p| p == path) {
                out.target_paths.push(path.to_string());
            }
            if !current_paths.iter().any(|p| p == path) {
                current_paths.push(path.to_string());
            }
        } else if line == "*** End Patch" {
            flush_current(&mut current_paths, &mut current_changed, out);
        } else if !current_paths.is_empty() {
            // Codex R47 P2 #8: Inside a structured `*** Add/Update/Delete File:` section,
            // Codex `apply_patch` has NO unified-diff `+++`/`---` headers — every `+` or `-`
            // prefix line is real content (e.g., removing a `-- SQL comment` produces `--- ...`)!
            if line.starts_with('+') || line.starts_with('-') {
                changed += 1;
                current_changed += 1;
            }
        } else if (line.starts_with('+') && !line.starts_with("+++"))
            || (line.starts_with('-') && !line.starts_with("---"))
        {
            changed += 1;
            current_changed += 1;
        }
    }
    flush_current(&mut current_paths, &mut current_changed, out);
    out.changed_lines = changed;
}

/// Detects only unmistakable large inline code file writes run via Codex shell/Bash
/// (e.g., `apply_patch << 'EOF'`, `cat << 'EOF' > src/foo.ts`, or PowerShell `Set-Content`).
/// Normal shell commands (`git`, `npm test`, `cargo test`, `ls`, `rg`) stay untouched (`is_edit_tool = false`).
fn inspect_codex_bash_write(cmd: &str, out: &mut ToolInspection) {
    if cmd.contains("*** Add File:") || cmd.contains("*** Update File:") {
        out.is_edit_tool = true;
        parse_apply_patch_into(cmd, out);
        return;
    }

    let line_count = cmd.lines().count();
    if line_count < SMALL_EDIT_MAX_LINES_MAXIMUM {
        return;
    }

    // Check for heredoc or PowerShell Set-Content/Out-File redirection into a path
    let has_write_op = cmd.contains("<<")
        || cmd.contains("Set-Content")
        || cmd.contains("Out-File")
        || cmd.contains("WriteAllText");
    if !has_write_op {
        return;
    }

    // Extract candidate file tokens that look like code/test file paths
    for token in cmd.split(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | ';' | ')' | '('))
    {
        let clean = token.trim_start_matches('>').trim();
        if clean.len() < 4 || clean.starts_with('-') || clean.contains("://") {
            continue;
        }
        if is_code_or_test_path(clean, line_count) {
            out.is_edit_tool = true;
            out.is_create_or_overwrite = true;
            out.target_paths.push(clean.to_string());
            out.changed_lines = line_count.saturating_sub(2);
            record_target_file_edit(
                &mut out.target_file_edits,
                &[clean.to_string()],
                out.changed_lines,
            );
            break;
        }
    }
}

pub fn evaluate_pre_tool(
    cfg: &EquinoxConfig,
    provider: &HookProvider,
    inspection: &ToolInspection,
    env: &HookEnvSnapshot,
) -> PreToolDecision {
    if !cfg.routing.enforce_hooks || !inspection.is_edit_tool {
        return PreToolDecision::Allow;
    }

    let mode = cfg.routing.offload_mode.trim().to_ascii_lowercase();
    if mode != "maximum" && mode != "balanced" {
        return PreToolDecision::Allow;
    }

    if inspection.target_paths.is_empty() {
        return PreToolDecision::Allow;
    }

    // Filter to offloadable code/test targets (always allow docs, configs, SQL migrations, agent metadata)
    let mut code_targets: Vec<&String> = Vec::new();
    let mut any_test_file = false;
    for path in &inspection.target_paths {
        if is_protected_or_non_code_path(path) {
            continue;
        }
        if is_test_file(path) {
            any_test_file = true;
            code_targets.push(path);
        } else if is_code_or_test_path(path, inspection.changed_lines) {
            code_targets.push(path);
        }
    }

    if code_targets.is_empty() {
        return PreToolDecision::Allow;
    }

    // Threshold gate: tiny surgical edits always stay instant
    let should_offload = if mode == "maximum" {
        inspection.changed_lines >= SMALL_EDIT_MAX_LINES_MAXIMUM
    } else {
        // Balanced mode: enforce on tests (>= 10 lines), regular code edits (>= 25 lines within adaptive cap),
        // large file creations (>= 35 lines), or multi-file batches (>= 3 files & >= 25 lines)
        (any_test_file && inspection.changed_lines >= SMALL_EDIT_MAX_LINES_BALANCED_TEST)
            || inspection.changed_lines >= SMALL_EDIT_MAX_LINES_BALANCED_CODE
            || (inspection.is_create_or_overwrite
                && inspection.changed_lines >= SMALL_CREATE_MAX_LINES_BALANCED)
            || (code_targets.len() >= 3 && inspection.changed_lines >= 25)
    };

    if !should_offload {
        return PreToolDecision::Allow;
    }

    // Safety Guard 1: Never block if no local model/engine is available
    if !env.local_endpoint_online && !env.local_model_on_disk {
        return PreToolDecision::Allow;
    }

    // Safety Guard 2 (C2-M05): Anti-crash RAM floor (including hybrid GPU+RAM/Magnitude MoE spill!)
    // Applied independently of mere TCP port reachability whenever cold load RAM is measured!
    if env.available_ram_mb > 0 && env.available_ram_mb < env.required_free_ram_mb {
        return PreToolDecision::Allow;
    }

    // Safety Guard 3: Anti-deadlock cooldown — if a local Work Order failed recently on this repo/file, allow direct edit!
    if env.recent_failed_wo {
        return PreToolDecision::Allow;
    }

    // Resource Budget Envelope Guard: when user's RAM/VRAM/CPU ceiling is hit, let frontier edit directly
    if !env.within_resource_budget && !any_test_file {
        return PreToolDecision::Allow;
    }

    // Hybrid Architecture Guard 4 (Dynamic Adaptive Frontier per Provider × Model):
    // Scales automatically from L0 (1 arq/250L) up to L4 (5 arq/1400L) as real Net ROI proves out!
    let max_files_gate = env.adaptive_max_files.max(1);
    if env.any_large_existing_file && !any_test_file {
        return PreToolDecision::Allow;
    }
    if code_targets.len() > max_files_gate && !any_test_file {
        return PreToolDecision::Allow;
    }

    // Safety Guard 5 (Anti-Queue-Pileup): if the local GPU is ALREADY busy with an active job,
    // let frontier edit directly immediately — NEVER force multiple agents to stack behind 1 GPU!
    let max_conc = cfg.routing.max_concurrent_local_jobs.clamp(1, 3);
    if env.active_local_jobs >= max_conc {
        return PreToolDecision::Allow;
    }

    let primary_file = code_targets[0].clone();
    let basename = Path::new(&primary_file)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&primary_file);
    let mode_title = if mode == "maximum" {
        "Modo Híbrido Econômico"
    } else {
        "Modo Equilibrado"
    };
    let repo_hint = inspection
        .cwd
        .as_deref()
        .unwrap_or("<caminho_do_repositorio>");
    let files_hint_json = serde_json::to_string(&code_targets).unwrap_or_else(|_| "[]".into());

    let reason = format!(
        "[Equinox Hook — {mode_title} · Perfil {} (até {} arq / ≤{} linhas)] Fatia em `{basename}` (~{} linhas via {}) ideal para offload gratuito.\n\
         AÇÃO RECOMENDADA: delegue 1 fatia por vez via `equinox_offload_task` com:\n\
         - `repo_path`: \"{repo_hint}\"\n\
         - `files_hint`: {files_hint_json}\n\
         - `wait`: true (retorna pronto em 1 chamada — NUNCA empilhe workers nem agende timers de polling)\n\
         - `spec`: instruções objetivas e concisas com âncoras exatas e `verify_cmd`\n\
         - acima do seu nível {} ou GPU ocupada, edite direto no frontier ou delegue via `target_engine: \"codex\"`/`\"gemini\"`; abaixo, deixe `target_engine: \"local\"` (GPU grátis `{}`).",
        env.adaptive_level_code,
        env.adaptive_max_files,
        env.adaptive_max_lines,
        inspection.changed_lines,
        provider.label(),
        env.adaptive_level_code,
        cfg.local_engine.coder_model_name()
    );

    PreToolDecision::Deny {
        reason,
        primary_file,
        changed_lines: inspection.changed_lines,
    }
}

fn probe_hook_env(
    cfg: &EquinoxConfig,
    provider: &HookProvider,
    db: Option<&Db>,
    inspection: &ToolInspection,
) -> HookEnvSnapshot {
    let allowance = db.map(|d| crate::adaptive::effective_allowance_for(d, cfg, provider.id()));
    let adaptive_max_files = allowance.as_ref().map(|a| a.spec.max_files).unwrap_or(2);
    let adaptive_max_lines = allowance.as_ref().map(|a| a.spec.max_file_lines).unwrap_or(450);
    let adaptive_level_code = allowance
        .as_ref()
        .map(|a| a.spec.code.clone())
        .unwrap_or_else(|| "L1".to_string());
    let within_resource_budget = allowance.as_ref().map(|a| a.within_budget).unwrap_or(true);
    // M-07 + C2-M05 + M-04: STRICT model-aware HTTP(S) `/models` readiness for the ACTUAL CODER LANE
    // (`for_coder_role`) — ZERO TCP-only fallback that a random listener or broken HTTPS server could spoof!
    let coder_cfg = cfg.local_engine.for_coder_role();
    let endpoint_probe = probe_coder_endpoint_readiness(&coder_cfg);
    let local_endpoint_online = endpoint_probe == EndpointProbeOutcome::Ready;
    // M-04 + M2: Managed cold-start readiness requires:
    // 1) Endpoint is CONFIRMED offline (`ConnectionRefused`) — NEVER occupied by an unrelated,
    //    unresponsive, timing-out, or TLS-failing listener!
    // 2) `managed_llama_server` mode with valid GGUF (`b"GGUF"` + > 1 MiB)
    // 3) Launchable regular file from the SINGLE canonical `resolve_llama_server_bin`!
    let local_model_on_disk = endpoint_probe == EndpointProbeOutcome::ConfirmedOffline
        && coder_cfg.mode == "managed_llama_server"
        && coder_cfg
            .model_path
            .as_deref()
            .map(is_valid_gguf_file)
            .unwrap_or(false)
        && coder_cfg.resolve_llama_server_bin().is_some();

    // C2-M05 + M-04: Share the EXACT same placement-aware VRAM/RAM admission calculation as engine
    // runtime so online Ollama on a 16 GiB GPU NEVER falls back to 0-VRAM (~9.7 GiB) thresholds!
    let (available_ram_mb, required_free_ram_mb) = {
        let mut sys = System::new();
        sys.refresh_memory();
        let avail = sys.available_memory() / (1024 * 1024);
        let vram_total = crate::config::detect_hardware().gpu.map(|g| g.vram_total_mb);
        (avail, cfg.effective_min_free_ram_mb(vram_total))
    };

    let recent_failed_wo = db
        .and_then(|d| {
            d.has_recent_failed_work_order(
                inspection.cwd.as_deref(),
                &inspection.target_paths,
                FAILED_WO_COOLDOWN_SECS,
            )
            .ok()
        })
        .unwrap_or(false);

    let any_large_existing_file = inspection.target_paths.iter().any(|p| {
        if is_test_file(p) {
            return false;
        }
        let candidate = Path::new(p);
        let resolved = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else if let Some(cwd) = inspection.cwd.as_deref() {
            Path::new(cwd).join(p)
        } else {
            candidate.to_path_buf()
        };
        if resolved.is_file() {
            if let Ok(meta) = std::fs::metadata(&resolved) {
                let fast_bytes = (adaptive_max_lines as u64).saturating_mul(65).max(24_000);
                if meta.len() > fast_bytes {
                    return true;
                }
            }
            if let Ok(text) = std::fs::read_to_string(&resolved) {
                return text.lines().count() > adaptive_max_lines;
            }
        }
        false
    });

    let active_local_jobs = db
        .and_then(|d| d.count_active_local_work_orders().ok())
        .unwrap_or(0);

    HookEnvSnapshot {
        local_endpoint_online,
        local_model_on_disk,
        available_ram_mb,
        required_free_ram_mb,
        recent_failed_wo,
        any_large_existing_file,
        active_local_jobs,
        adaptive_max_files,
        adaptive_max_lines,
        adaptive_level_code,
        within_resource_budget,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndpointProbeOutcome {
    Ready,
    OccupiedWrongModel,
    /// M2: Timeout, TLS error, protocol error, invalid URL, or indeterminate failure —
    /// NEVER permits managed cold-start disk fallback!
    Indeterminate,
    /// M2: Confirmed TCP `ConnectionRefused` on a valid loopback endpoint — safe for cold-start fallback.
    ConfirmedOffline,
}

fn is_confirmed_connection_refused(err: &reqwest::Error) -> bool {
    if err.is_timeout() {
        return false;
    }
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

/// C2-M05 + M-04 + M-11 + M2: Bounded HTTP(S) `/models` readiness probe distinguishing:
/// - `Ready`: valid OpenAI `/models` JSON advertising the configured model (or managed GGUF match)
/// - `OccupiedWrongModel`: live HTTP server occupying the endpoint with an incompatible model / payload
/// - `Indeterminate`: unresponsive listener (timeout), TLS/protocol error, invalid URL, or non-HTTPS remote
/// - `ConfirmedOffline`: confirmed TCP `ConnectionRefused` (the ONLY offline state eligible for managed cold-start!)
fn probe_coder_endpoint_readiness(coder_cfg: &crate::config::LocalEngineConfig) -> EndpointProbeOutcome {
    let Ok(url) = crate::config::LocalEngineConfig::parse_http_endpoint_url(&coder_cfg.endpoint) else {
        return EndpointProbeOutcome::Indeterminate;
    };
    let is_loopback = crate::config::LocalEngineConfig::is_loopback_url(&url);
    // H-07: Never send hook discovery probes to plaintext non-loopback `http://` endpoints!
    if !is_loopback && !url.scheme().eq_ignore_ascii_case("https") {
        return EndpointProbeOutcome::Indeterminate;
    }
    let models_url = format!("{}/models", coder_cfg.endpoint.trim_end_matches('/'));
    let want = coder_cfg.model.trim().to_string();
    let mode = coder_cfg.mode.clone();
    let endpoint = coder_cfg.endpoint.clone();
    let primary_backend = coder_cfg.primary_backend.clone();
    let is_mag = crate::config::LocalEngineConfig::is_magnitude_endpoint(&coder_cfg.endpoint);
    let is_managed = coder_cfg.mode == "managed_llama_server";
    let model_path = coder_cfg.model_path.clone();
    let auth_key = coder_cfg
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    // Run bounded async probe on an isolated helper thread so it works cleanly from BOTH sync and Tokio callers!
    std::thread::spawn(move || -> EndpointProbeOutcome {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return EndpointProbeOutcome::Indeterminate;
        };
        rt.block_on(async move {
            let mut builder = reqwest::Client::builder()
                .connect_timeout(Duration::from_millis(250))
                .timeout(Duration::from_millis(380))
                .redirect(reqwest::redirect::Policy::none());
            if is_loopback {
                builder = builder.no_proxy();
            }
            let Ok(client) = builder.build() else {
                return EndpointProbeOutcome::Indeterminate;
            };
            let mut req = client.get(&models_url);
            if let Some(ref k) = auth_key {
                req = req.bearer_auth(k);
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    if is_loopback && is_confirmed_connection_refused(&e) {
                        return EndpointProbeOutcome::ConfirmedOffline;
                    }
                    // M2: On Windows, TCP loopback `WSAECONNREFUSED` takes ~2050ms due to SYN
                    // retransmits, whereas an occupied/hanging/TLS-failing listener completes TCP
                    // connect in <5ms (`e.is_connect() == false`). Only when TCP connect itself
                    // failed on a managed loopback endpoint do we confirm genuine `ConnectionRefused`!
                    if is_loopback && is_managed && e.is_connect() {
                        if let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) {
                            let clean_host = host.trim_matches(|c| c == '[' || c == ']');
                            let tcp_res = tokio::time::timeout(
                                Duration::from_millis(2400),
                                tokio::net::TcpStream::connect((clean_host, port)),
                            )
                            .await;
                            if let Ok(Err(io_err)) = tcp_res {
                                if io_err.kind() == std::io::ErrorKind::ConnectionRefused {
                                    return EndpointProbeOutcome::ConfirmedOffline;
                                }
                            }
                        }
                    }
                    return EndpointProbeOutcome::Indeterminate;
                }
            };
            if !resp.status().is_success() {
                return EndpointProbeOutcome::OccupiedWrongModel;
            }
            let Ok(bytes) = crate::llm::read_response_bytes_bounded(resp, 256 * 1024).await else {
                return EndpointProbeOutcome::OccupiedWrongModel;
            };
            let Some(models) = crate::llm::parse_openai_models_response(&bytes) else {
                return EndpointProbeOutcome::OccupiedWrongModel;
            };
            // C13-M10: Reuse the exact runtime `model_present_in_inventory` predicate (plus explicit
            // Magnitude lazy-load when `/models` is empty and a model name is configured) so hook
            // readiness NEVER accepts empty model names or Ollama implicit-tag matches on LM Studio!
            let present = crate::llm::model_present_in_inventory(
                &models,
                &want,
                &endpoint,
                &mode,
                primary_backend.as_deref(),
                model_path.as_deref(),
            );
            let mag_lazy_ok = is_mag && !want.is_empty() && models.is_empty();
            if present || mag_lazy_ok {
                EndpointProbeOutcome::Ready
            } else {
                EndpointProbeOutcome::OccupiedWrongModel
            }
        })
    })
    .join()
    .unwrap_or(EndpointProbeOutcome::Indeterminate)
}

/// M-04: Verifies `model_path` is a real GGUF weight file (`b"GGUF"` 4-byte magic header + > 1 MiB)
/// so an arbitrary file on disk can NEVER spoof managed llama-server cold-start readiness!
fn is_valid_gguf_file(raw_path: &str) -> bool {
    use std::io::Read;
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(meta) = std::fs::metadata(trimmed) else {
        return false;
    };
    if !meta.is_file() || meta.len() <= 1024 * 1024 {
        return false;
    }
    let Ok(mut f) = std::fs::File::open(trimmed) else {
        return false;
    };
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).is_ok() && &magic == b"GGUF"
}

pub fn is_protected_or_non_code_path(raw: &str) -> bool {
    let norm = raw.replace('\\', "/").to_ascii_lowercase();
    let blocked_segments = [
        "/.gemini/",
        "/.claude/",
        "/.codex/",
        "/.equinox/",
        "/.agents/",
        "/brain/",
        "/scratch/",
        "/node_modules/",
        "/target/",
        "/vendor/",
        "/.git/",
    ];
    if blocked_segments.iter().any(|seg| norm.contains(seg)) {
        return true;
    }

    let file_name = Path::new(&norm)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");

    // Always allow core config & lock files
    if matches!(
        file_name,
        "package.json"
            | "package-lock.json"
            | "tsconfig.json"
            | "settings.json"
            | "hooks.json"
            | "mcp_config.json"
            | "claude_desktop_config.json"
            | "composer.json"
            | "composer.lock"
            | "manifest.json"
            | "vercel.json"
            | "wrangler.json"
            | "cargo.toml"
            | "cargo.lock"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | ".gitignore"
            | ".dockerignore"
            | ".env"
            | ".env.example"
            | ".env.local"
    ) || file_name.starts_with("tsconfig.")
        || file_name.starts_with("docker-compose")
        || file_name.starts_with(".eslintrc")
        || file_name.starts_with(".prettierrc")
        || file_name.starts_with(".env.")
    {
        return true;
    }

    let ext = Path::new(&norm)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");

    matches!(
        ext,
        "md" | "mdx"
            | "txt"
            | "rst"
            | "sql"
            | "toml"
            | "ini"
            | "cfg"
            | "conf"
            | "lock"
            | "log"
            | "csv"
            | "svg"
            | "png"
            | "jpg"
            | "jpeg"
            | "webp"
            | "ico"
            | "pdf"
    )
}

pub fn is_test_file(raw: &str) -> bool {
    let norm = raw.replace('\\', "/").to_ascii_lowercase();
    let file_name = Path::new(&norm)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");

    file_name.contains(".test.")
        || file_name.contains(".spec.")
        || file_name.contains("_test.")
        || file_name.ends_with("test.php")
        || file_name.ends_with("tests.php")
        || norm.contains("/__tests__/")
        || norm.contains("/tests/")
        || norm.contains("/spec/")
}

pub fn is_code_or_test_path(raw: &str, changed_lines: usize) -> bool {
    if is_protected_or_non_code_path(raw) {
        return false;
    }
    let norm = raw.replace('\\', "/").to_ascii_lowercase();
    let ext = Path::new(&norm)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");

    if ext == "json" {
        // Offload substantial non-config JSON files (e.g., i18n locale dictionaries / fixtures)
        return changed_lines >= 15;
    }

    matches!(
        ext,
        "rs" | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "vue"
            | "svelte"
            | "php"
            | "py"
            | "go"
            | "java"
            | "kt"
            | "swift"
            | "dart"
            | "cs"
            | "cpp"
            | "cc"
            | "c"
            | "h"
            | "hpp"
            | "rb"
            | "ex"
            | "exs"
            | "scala"
            | "zig"
            | "gd"
            | "gdshader"
            | "glsl"
            | "wgsl"
            | "hlsl"
            | "lua"
            | "yml"
            | "yaml"
            | "css"
            | "scss"
            | "sass"
            | "less"
            | "html"
            | "sh"
            | "ps1"
    )
}

/// Evaluates non-blocking contextual local-GPU suggestions for Claude `Read` (large files)
/// and Claude `Agent` (paid subagent spawns). Always returns an advisory whisper (never denies).
pub fn build_smart_tool_whisper(
    cfg: &EquinoxConfig,
    provider: &HookProvider,
    payload: &Value,
) -> Option<String> {
    if !matches!(provider, HookProvider::Claude) || !cfg.routing.enforce_hooks {
        return None;
    }
    let tname = payload
        .get("tool_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let args = payload.get("tool_input").unwrap_or(&Value::Null);
    let model = cfg.local_engine.coder_model_name();

    match tname.as_str() {
        "read" => {
            // Skip narrow slices (limit <= 200 lines)
            if let Some(limit) = args.get("limit").and_then(|v| v.as_u64()) {
                if limit <= 200 {
                    return None;
                }
            }
            let file_path = first_str(args, &["file_path", "path", "Path"])?;
            let path_obj = Path::new(file_path);
            let meta = std::fs::metadata(path_obj).ok()?;
            let size_bytes = meta.len();
            if size_bytes < 16 * 1024 {
                return None;
            }
            let est_lines = std::fs::read_to_string(path_obj)
                .map(|s| s.lines().count())
                .unwrap_or((size_bytes / 42) as usize);
            if est_lines < 450 && size_bytes < 22 * 1024 {
                return None;
            }
            let basename = path_obj
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(file_path);
            Some(format!(
                "[Equinox Compressor Local — $0] `{basename}` tem ~{est_lines} linhas. Em vez de queimar tokens pagos lendo arquivos longos inteiros, use `equinox_compress_context(paths=[\"{file_path}\"], question=\"...\")` na GPU local (`{model}`) para receber um dossiê cirúrgico (~300 tokens)!"
            ))
        }
        "agent" | "task" => {
            let sub_type = first_str(args, &["subagent_type", "type"]).unwrap_or("subagente");
            Some(format!(
                "[Equinox Hub — GPU Local Grátis] Antes de abrir `{sub_type}` pago para ler arquivos longos ou escrever testes/mocks/i18n/helpers, lembre que sua GPU local (`{model}`, $0) executa `equinox_compress_context` e `equinox_offload_task(wait=true)` em segundos preservando sua cota semanal!"
            ))
        }
        _ => None,
    }
}

fn maybe_pop_smart_tool_whisper(
    cfg: &EquinoxConfig,
    provider: &HookProvider,
    payload: &Value,
) -> Option<String> {
    if cfg!(test) {
        return None;
    }
    let hint = build_smart_tool_whisper(cfg, provider, payload)?;
    let marker = EquinoxConfig::home_dir().join(format!("smart_hint_ts_{}.txt", provider.id()));
    let now_epoch = chrono::Utc::now().timestamp();
    if let Ok(prev) = std::fs::read_to_string(&marker) {
        if let Ok(ts) = prev.trim().parse::<i64>() {
            if now_epoch - ts < SMART_HINT_COOLDOWN_SECS {
                return None;
            }
        }
    }
    let _ = std::fs::write(&marker, now_epoch.to_string());
    Some(hint)
}

fn first_str<'a>(obj: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for k in keys {
        if let Some(s) = obj.get(*k).and_then(|v| v.as_str()) {
            return Some(s);
        }
    }
    None
}

fn count_lines(s: &str) -> usize {
    if s.is_empty() {
        0
    } else {
        s.lines().count().max(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::WorkOrder;
    use chrono::Utc;
    use uuid::Uuid;

    fn test_cfg(mode: &str) -> EquinoxConfig {
        let mut cfg = EquinoxConfig::default();
        cfg.routing.offload_mode = mode.to_string();
        cfg.routing.enforce_hooks = true;
        cfg
    }

    fn ready_env() -> HookEnvSnapshot {
        HookEnvSnapshot {
            local_endpoint_online: true,
            local_model_on_disk: true,
            available_ram_mb: 16384,
            required_free_ram_mb: 3072,
            recent_failed_wo: false,
            any_large_existing_file: false,
            active_local_jobs: 0,
            adaptive_max_files: 2,
            adaptive_max_lines: 450,
            adaptive_level_code: "L1".to_string(),
            within_resource_budget: true,
        }
    }

    fn sample_code(lines: usize) -> String {
        (0..lines)
            .map(|i| format!("export const line_{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn antigravity_write_file_blocks_large_code_in_maximum_mode() {
        let payload = json!({
            "hookEventName": "PreToolUse",
            "cwd": "D:/Projects/AcmeApp",
            "toolCall": {
                "id": "call_1",
                "name": "write_file",
                "args": {
                    "Path": "D:/Projects/AcmeApp/web/src/stores/booking.ts",
                    "Content": sample_code(28)
                }
            }
        });
        let insp = parse_tool_inspection(&HookProvider::Gemini, &payload);
        assert!(insp.is_edit_tool);
        assert_eq!(insp.changed_lines, 28);

        let dec = evaluate_pre_tool(&test_cfg("maximum"), &HookProvider::Gemini, &insp, &ready_env());
        match dec {
            PreToolDecision::Deny {
                reason,
                primary_file,
                changed_lines,
            } => {
                assert!(primary_file.ends_with("booking.ts"));
                assert_eq!(changed_lines, 28);
                assert!(reason.contains("equinox_offload_task"));
                assert!(reason.contains("Modo Híbrido"));
            }
            PreToolDecision::Allow => panic!("expected Deny for 28-line ts file in maximum mode"),
        }
    }

    #[test]
    fn claude_edit_allows_small_surgical_fix_and_blocks_large_multiedit() {
        let small = json!({
            "tool_name": "Edit",
            "cwd": "D:/Projects/AcmeApp",
            "tool_input": {
                "file_path": "D:/Projects/AcmeApp/app/Services/RateService.php",
                "old_string": "$a = 1;\n$b = 2;",
                "new_string": "$a = 2;\n$b = 3;"
            }
        });
        let small_insp = parse_tool_inspection(&HookProvider::Claude, &small);
        assert_eq!(
            evaluate_pre_tool(&test_cfg("maximum"), &HookProvider::Claude, &small_insp, &ready_env()),
            PreToolDecision::Allow
        );

        let multi = json!({
            "tool_name": "MultiEdit",
            "cwd": "D:/Projects/AcmeApp",
            "tool_input": {
                "file_path": "D:/Projects/AcmeApp/app/Services/RateService.php",
                "edits": [
                    { "old_string": "a", "new_string": sample_code(8) },
                    { "old_string": "b", "new_string": sample_code(9) }
                ]
            }
        });
        let multi_insp = parse_tool_inspection(&HookProvider::Claude, &multi);
        assert_eq!(multi_insp.changed_lines, 17);
        assert!(matches!(
            evaluate_pre_tool(&test_cfg("maximum"), &HookProvider::Claude, &multi_insp, &ready_env()),
            PreToolDecision::Deny { .. }
        ));
    }

    #[test]
    fn codex_apply_patch_and_bash_write_are_intercepted_while_normal_bash_is_allowed() {
        let patch_lines: String = (0..18)
            .map(|i| format!("+export function fn_{i}() {{ return {i}; }}"))
            .collect::<Vec<_>>()
            .join("\n");
        let patch = format!(
            "*** Begin Patch\n*** Add File: src/utils/billing.ts\n{patch_lines}\n*** End Patch"
        );
        let payload = json!({
            "tool_name": "apply_patch",
            "cwd": "D:/Projects/AcmeApp",
            "tool_input": { "patch": patch }
        });
        let insp = parse_tool_inspection(&HookProvider::Codex, &payload);
        assert_eq!(insp.target_paths, vec!["src/utils/billing.ts"]);
        assert_eq!(insp.changed_lines, 18);
        assert!(matches!(
            evaluate_pre_tool(&test_cfg("maximum"), &HookProvider::Codex, &insp, &ready_env()),
            PreToolDecision::Deny { .. }
        ));

        // Normal Bash command (git status / cargo test) must NEVER be blocked
        let normal_bash = json!({
            "tool_name": "Bash",
            "cwd": "D:/Projects/Equinox",
            "tool_input": { "command": "git status --short && cargo test" }
        });
        let bash_insp = parse_tool_inspection(&HookProvider::Codex, &normal_bash);
        assert!(!bash_insp.is_edit_tool);
        assert_eq!(
            evaluate_pre_tool(&test_cfg("maximum"), &HookProvider::Codex, &bash_insp, &ready_env()),
            PreToolDecision::Allow
        );

        // Large heredoc writing a .ts file via Bash in Codex IS intercepted
        let heredoc = format!(
            "cat << 'EOF' > src/utils/rates.ts\n{}\nEOF",
            sample_code(20)
        );
        let write_bash = json!({
            "tool_name": "Bash",
            "cwd": "D:/Projects/AcmeApp",
            "tool_input": { "command": heredoc }
        });
        let write_insp = parse_tool_inspection(&HookProvider::Codex, &write_bash);
        assert!(write_insp.is_edit_tool);
        assert!(matches!(
            evaluate_pre_tool(&test_cfg("maximum"), &HookProvider::Codex, &write_insp, &ready_env()),
            PreToolDecision::Deny { .. }
        ));
    }

    #[test]
    fn non_code_files_and_balanced_mode_rules_are_respected() {
        // Markdown & SQL always allowed even in maximum mode
        for path in [
            "D:/Projects/AcmeApp/docs/PLAN.md",
            "D:/Projects/AcmeApp/database/migrations/2026_add_folios.sql",
            "C:/Users/dev/.claude/settings.json",
            "D:/Projects/AcmeApp/package.json",
        ] {
            let p = json!({
                "tool_name": "Write",
                "tool_input": { "file_path": path, "content": sample_code(60) }
            });
            let insp = parse_tool_inspection(&HookProvider::Claude, &p);
            assert_eq!(
                evaluate_pre_tool(&test_cfg("maximum"), &HookProvider::Claude, &insp, &ready_env()),
                PreToolDecision::Allow,
                "expected Allow for {path}"
            );
        }

        // Balanced mode: allows 20-line edit in regular source file, denies 20-line edit in test file
        let src_edit = json!({
            "tool_name": "Edit",
            "tool_input": {
                "file_path": "src/service.ts",
                "old_string": "x",
                "new_string": sample_code(20)
            }
        });
        let test_edit = json!({
            "tool_name": "Edit",
            "tool_input": {
                "file_path": "src/service.spec.ts",
                "old_string": "x",
                "new_string": sample_code(20)
            }
        });
        assert_eq!(
            evaluate_pre_tool(
                &test_cfg("balanced"),
                &HookProvider::Claude,
                &parse_tool_inspection(&HookProvider::Claude, &src_edit),
                &ready_env()
            ),
            PreToolDecision::Allow
        );
        assert!(matches!(
            evaluate_pre_tool(
                &test_cfg("balanced"),
                &HookProvider::Claude,
                &parse_tool_inspection(&HookProvider::Claude, &test_edit),
                &ready_env()
            ),
            PreToolDecision::Deny { .. }
        ));
    }

    #[test]
    fn safety_guards_prevent_deadlocks_and_oom() {
        let payload = json!({
            "tool_name": "Write",
            "cwd": "D:/Projects/AcmeApp",
            "tool_input": {
                "file_path": "D:/Projects/AcmeApp/src/foo.ts",
                "content": sample_code(30)
            }
        });
        let insp = parse_tool_inspection(&HookProvider::Claude, &payload);

        // 1. Recent failed Work Order -> automatic unblock!
        let mut failed_env = ready_env();
        failed_env.recent_failed_wo = true;
        assert_eq!(
            evaluate_pre_tool(&test_cfg("maximum"), &HookProvider::Claude, &insp, &failed_env),
            PreToolDecision::Allow
        );

        // 2. No local engine/model available -> automatic unblock!
        let no_local = HookEnvSnapshot {
            local_endpoint_online: false,
            local_model_on_disk: false,
            available_ram_mb: 16384,
            required_free_ram_mb: 3072,
            recent_failed_wo: false,
            any_large_existing_file: false,
            active_local_jobs: 0,
            adaptive_max_files: 2,
            adaptive_max_lines: 450,
            adaptive_level_code: "L1".to_string(),
            within_resource_budget: true,
        };
        assert_eq!(
            evaluate_pre_tool(&test_cfg("maximum"), &HookProvider::Claude, &insp, &no_local),
            PreToolDecision::Allow
        );

        // 2b. Hybrid Architecture Guard: large existing non-test file (>450 lines) passes directly to frontier!
        let mut large_file_env = ready_env();
        large_file_env.any_large_existing_file = true;
        assert_eq!(
            evaluate_pre_tool(&test_cfg("maximum"), &HookProvider::Claude, &insp, &large_file_env),
            PreToolDecision::Allow
        );

        // 2c. Anti-Queue-Pileup Guard: when local GPU is already running 1 job, allow direct frontier edits!
        let mut busy_gpu_env = ready_env();
        busy_gpu_env.active_local_jobs = 1;
        assert_eq!(
            evaluate_pre_tool(&test_cfg("maximum"), &HookProvider::Claude, &insp, &busy_gpu_env),
            PreToolDecision::Allow
        );

        // 3. Low RAM on cold hybrid model (e.g. Qwen4-35B needing ~15 GB free RAM while PC has 6 GB free) -> automatic unblock!
        let mut managed_cfg = test_cfg("maximum");
        managed_cfg.local_engine.mode = "managed_llama_server".to_string();
        managed_cfg.routing.min_free_ram_mb = 3072;
        let low_ram = HookEnvSnapshot {
            local_endpoint_online: false,
            local_model_on_disk: true,
            available_ram_mb: 6000,
            required_free_ram_mb: 15000,
            recent_failed_wo: false,
            any_large_existing_file: false,
            active_local_jobs: 0,
            adaptive_max_files: 2,
            adaptive_max_lines: 450,
            adaptive_level_code: "L1".to_string(),
            within_resource_budget: true,
        };
        assert_eq!(
            evaluate_pre_tool(&managed_cfg, &HookProvider::Claude, &insp, &low_ram),
            PreToolDecision::Allow
        );

        // 4. DB recent failed Work Order query works end-to-end
        let dir = std::env::temp_dir().join(format!("equinox_hook_db_{}", Uuid::new_v4()));
        let db = Db::open(&dir.join("test.db")).unwrap();
        let now = Utc::now().to_rfc3339();
        let mut wo = WorkOrder {
            id: format!("wo_{}", &Uuid::new_v4().simple().to_string()[..10]),
            title: "Test slice".into(),
            spec: "Edit foo.ts".into(),
            repo_path: "D:/Projects/AcmeApp".into(),
            files_hint: vec!["src/foo.ts".into()],
            verify_cmd: None,
            use_worktree: false,
            worktree_path: None,
            branch_name: None,
            requested_by: "claude".into(),
            assigned_engine: "local".into(),
            escalate_to: None,
            status: "running".into(),
            max_steps: 8,
            steps_taken: 0,
            local_tokens_in: 0,
            local_tokens_out: 0,
            frontier_tokens_saved: 0,
            verify_passed: None,
            verify_output: None,
            git_diff: None,
            summary: None,
            error: None,
            local_model: "gpt-oss:20b".into(),
            local_model_label: None,
            task_category: "feature".into(),
            duration_ms: 0,
            diff_lines_added: 0,
            diff_lines_removed: 0,
            tool_errors: 0,
            quality_score: 0,
            audit_report: None,
            verified_patch_sha256: None,
            failure_category: None,
            created_at: now.clone(),
            started_at: Some(now.clone()),
            finished_at: None,
        };
        db.insert_work_order(&wo).unwrap();
        assert!(!db
            .has_recent_failed_work_order(
                Some("D:/Projects/AcmeApp"),
                &["D:/Projects/AcmeApp/src/foo.ts".into()],
                600
            )
            .unwrap());
        wo.status = "failed".into();
        wo.error = Some("local error".into());
        wo.finished_at = Some(Utc::now().to_rfc3339());
        db.update_work_order(&wo).unwrap();
        assert!(db
            .has_recent_failed_work_order(
                Some("D:/Projects/AcmeApp"),
                &["D:/Projects/AcmeApp/src/foo.ts".into()],
                600
            )
            .unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v511_godot_yaml_codex_exec_and_claude_smart_whispers() {
        // 1. Godot .gd/.gdshader and CI .yml are offloadable code, while pnpm-lock.yaml stays protected
        assert!(is_code_or_test_path("D:/Projects/CitySim/src/assets/AudioBank.gd", 14));
        assert!(is_code_or_test_path("D:/Projects/CitySim/shaders/fog.gdshader", 12));
        assert!(is_code_or_test_path("D:/Projects/AcmeApp/.github/workflows/deploy.yml", 12));
        assert!(!is_code_or_test_path("D:/Projects/AcmeApp/pnpm-lock.yaml", 200));
        assert!(!is_code_or_test_path("D:/Projects/AcmeApp/docker-compose.yml", 40));

        // 2. Codex `exec` with `input` containing apply_patch is intercepted, while read-only exec is allowed
        let exec_patch = json!({
            "tool_name": "exec",
            "cwd": "D:/Projects/CitySim",
            "tool_input": {
                "input": "*** Begin Patch\n*** Update File: src/assets/AudioBank.gd\n+func play_sfx():\n+    pass\n+var a = 1\n+var b = 2\n+var c = 3\n+var d = 4\n+var e = 5\n+var f = 6\n+var g = 7\n+var h = 8\n*** End Patch"
            }
        });
        let exec_insp = parse_tool_inspection(&HookProvider::Codex, &exec_patch);
        assert!(exec_insp.is_edit_tool);
        assert!(matches!(
            evaluate_pre_tool(&test_cfg("maximum"), &HookProvider::Codex, &exec_insp, &ready_env()),
            PreToolDecision::Deny { .. }
        ));

        let exec_read = json!({
            "tool_name": "exec",
            "cwd": "D:/Projects/CitySim",
            "tool_input": { "input": "rg -n 'play_sfx' src/" }
        });
        let read_insp = parse_tool_inspection(&HookProvider::Codex, &exec_read);
        assert!(!read_insp.is_edit_tool);

        // 3. Claude Agent & large-file Read emit non-blocking contextual hints; narrow Read stays silent
        let cfg = test_cfg("maximum");
        let agent_payload = json!({
            "tool_name": "Agent",
            "tool_input": { "subagent_type": "Explore", "prompt": "Search files" }
        });
        let agent_hint = build_smart_tool_whisper(&cfg, &HookProvider::Claude, &agent_payload);
        assert!(agent_hint.as_deref().unwrap_or("").contains("equinox_compress_context"));

        let tmp = std::env::temp_dir().join(format!("equinox_big_read_{}.ts", Uuid::new_v4()));
        let big_body = (0..520)
            .map(|i| format!("export const bigLine_{i} = 'padding_value_{i}_for_size_threshold';"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&tmp, &big_body).unwrap();

        let big_read = json!({
            "tool_name": "Read",
            "tool_input": { "file_path": tmp.to_string_lossy().to_string() }
        });
        assert!(build_smart_tool_whisper(&cfg, &HookProvider::Claude, &big_read)
            .as_deref()
            .unwrap_or("")
            .contains("equinox_compress_context"));

        let narrow_read = json!({
            "tool_name": "Read",
            "tool_input": { "file_path": tmp.to_string_lossy().to_string(), "limit": 120 }
        });
        assert!(build_smart_tool_whisper(&cfg, &HookProvider::Claude, &narrow_read).is_none());

        let _ = std::fs::remove_file(&tmp);

        // M-04 (Cycle 7): Occupied managed endpoint advertising an unrelated model MUST return
        // `OccupiedWrongModel` (so hook does NOT admit unusable on-disk cold-start fallback)!
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_handle = std::thread::spawn(move || {
            use std::io::{Read, Write};
            if let Ok((mut stream, _)) = listener.accept() {
                let mut b = [0u8; 2048];
                let _ = stream.read(&mut b);
                let body = r#"{"data":[{"id":"unrelated-server-model"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let mut occupied_cfg = crate::config::EquinoxConfig::default().local_engine;
        occupied_cfg.mode = "managed_llama_server".into();
        occupied_cfg.endpoint = format!("http://{addr}/v1");
        occupied_cfg.model = "expected-qwen4".into();
        occupied_cfg.model_path = Some("C:/models/expected-qwen4.gguf".into());
        assert_eq!(
            probe_coder_endpoint_readiness(&occupied_cfg),
            EndpointProbeOutcome::OccupiedWrongModel,
            "M-04: Occupied managed port serving unrelated model MUST return OccupiedWrongModel!"
        );
        let _ = srv_handle.join();

        // Cycle 8 M2: Occupied port that accepts TCP connection and hangs (timeout > 380ms) MUST
        // return `Indeterminate` (NOT `ConfirmedOffline`!) so disk cold-start fallback is BLOCKED!
        let hang_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let hang_addr = hang_listener.local_addr().unwrap();
        let hang_handle = std::thread::spawn(move || {
            if let Ok((_stream, _)) = hang_listener.accept() {
                std::thread::sleep(Duration::from_millis(700));
            }
        });
        let mut hang_cfg = crate::config::EquinoxConfig::default().local_engine;
        hang_cfg.mode = "managed_llama_server".into();
        hang_cfg.endpoint = format!("http://{hang_addr}/v1");
        hang_cfg.model = "expected-qwen4".into();
        assert_eq!(
            probe_coder_endpoint_readiness(&hang_cfg),
            EndpointProbeOutcome::Indeterminate,
            "M2: Occupied unresponsive port timing out MUST return Indeterminate, NEVER ConfirmedOffline!"
        );
        let _ = hang_handle.join();

        // M2: Garbage/protocol-failing listener (accepts TCP and writes invalid non-HTTP bytes)
        // MUST also return `Indeterminate` (NOT `ConfirmedOffline`)!
        let proto_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proto_addr = proto_listener.local_addr().unwrap();
        let proto_handle = std::thread::spawn(move || {
            use std::io::Write;
            if let Ok((mut stream, _)) = proto_listener.accept() {
                let _ = stream.write_all(b"\x16\x03\x01NOT_HTTP_GARBAGE\r\n");
            }
        });
        let mut proto_cfg = crate::config::EquinoxConfig::default().local_engine;
        proto_cfg.mode = "managed_llama_server".into();
        proto_cfg.endpoint = format!("http://{proto_addr}/v1");
        proto_cfg.model = "expected-qwen4".into();
        assert_eq!(
            probe_coder_endpoint_readiness(&proto_cfg),
            EndpointProbeOutcome::Indeterminate,
            "M2: Protocol/TLS-failing listener MUST return Indeterminate, NEVER ConfirmedOffline!"
        );
        let _ = proto_handle.join();

        // Confirmed unbound port (ConnectionRefused) MUST return ConfirmedOffline!
        let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);
        let mut closed_cfg = crate::config::EquinoxConfig::default().local_engine;
        closed_cfg.mode = "managed_llama_server".into();
        closed_cfg.endpoint = format!("http://{closed_addr}/v1");
        closed_cfg.model = "expected-qwen4".into();
        let closed_res = probe_coder_endpoint_readiness(&closed_cfg);
        assert_eq!(
            closed_res,
            EndpointProbeOutcome::ConfirmedOffline,
            "M2: Closed loopback port MUST confirm ConnectionRefused -> ConfirmedOffline! got: {closed_res:?}"
        );
    }

    #[test]
    fn c13_m10_hook_readiness_matches_runtime_inventory_semantics() {
        let spawn_models_server = |body: &'static str| -> String {
            use std::io::{Read, Write};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let mut s = stream;
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = s.write_all(resp.as_bytes());
                }
            });
            format!("http://{addr}/v1")
        };

        let lms_ep = spawn_models_server(r#"{"data":[{"id":"foo:latest"}]}"#);
        let mut lms_cfg = crate::config::EquinoxConfig::default().local_engine;
        lms_cfg.mode = "external".into();
        lms_cfg.primary_backend = Some("lm-studio".into());
        lms_cfg.endpoint = lms_ep.clone();
        lms_cfg.model = "foo".into();
        assert_eq!(
            probe_coder_endpoint_readiness(&lms_cfg),
            EndpointProbeOutcome::OccupiedWrongModel,
            "C13-M10: LM Studio MUST NOT treat `foo:latest` as satisfying exact model `foo`!"
        );

        let mut empty_cfg = lms_cfg.clone();
        empty_cfg.model = String::new();
        assert_eq!(
            probe_coder_endpoint_readiness(&empty_cfg),
            EndpointProbeOutcome::OccupiedWrongModel,
            "C13-M10: Empty configured model MUST NOT report Ready!"
        );

        let mut ollama_cfg = lms_cfg.clone();
        ollama_cfg.primary_backend = Some("ollama".into());
        assert_eq!(
            probe_coder_endpoint_readiness(&ollama_cfg),
            EndpointProbeOutcome::Ready,
            "C13-M10: Ollama SHOULD still match implicit `:latest` tag!"
        );

        let mag_ep = format!(
            "{}/inference/v1",
            spawn_models_server(r#"{"data":[]}"#).trim_end_matches("/v1")
        );
        let mut mag_cfg = crate::config::EquinoxConfig::default().local_engine;
        mag_cfg.mode = "external".into();
        mag_cfg.primary_backend = Some("magnitude".into());
        mag_cfg.endpoint = mag_ep;
        mag_cfg.model = "qwen3-coder-30b-a3b".into();
        assert_eq!(
            probe_coder_endpoint_readiness(&mag_cfg),
            EndpointProbeOutcome::Ready,
            "C13-M10: Magnitude lazy-load with empty `/models` and non-empty model MUST report Ready!"
        );
    }

    #[test]
    fn antigravity_pre_invocation_injects_strict_protojson_and_empty_noop() {
        let out = build_pre_invocation_output(&HookProvider::Gemini, Some("hello"));
        let obj = out.as_object().expect("PreInvocation output must be JSON object");
        assert_eq!(obj.len(), 1, "strict protojson must contain only injectSteps");
        assert_eq!(out["injectSteps"][0]["systemMessage"]["systemMessage"], "hello");

        assert_eq!(build_pre_invocation_output(&HookProvider::Gemini, None), json!({}));
        assert_eq!(build_pre_invocation_output(&HookProvider::Gemini, Some("   ")), json!({}));
        assert_eq!(build_pre_invocation_output(&HookProvider::Claude, Some("hello")), json!({}));
    }

    #[test]
    fn balanced_mode_redirects_medium_code_edits_25_lines_while_allowing_20_lines() {
        let edit_20 = json!({
            "toolCall": {
                "name": "edit_file",
                "args": {
                    "Path": "D:/Dev/games/Hearthbar/src/helper.gd",
                    "Target": "pass",
                    "Replacement": sample_code(20)
                }
            }
        });
        let edit_25 = json!({
            "toolCall": {
                "name": "edit_file",
                "args": {
                    "Path": "D:/Dev/games/Hearthbar/src/helper.gd",
                    "Target": "pass",
                    "Replacement": sample_code(25)
                }
            }
        });
        let cfg = test_cfg("balanced");
        assert_eq!(
            evaluate_pre_tool(
                &cfg,
                &HookProvider::Gemini,
                &parse_tool_inspection(&HookProvider::Gemini, &edit_20),
                &ready_env(),
            ),
            PreToolDecision::Allow
        );
        assert!(matches!(
            evaluate_pre_tool(
                &cfg,
                &HookProvider::Gemini,
                &parse_tool_inspection(&HookProvider::Gemini, &edit_25),
                &ready_env(),
            ),
            PreToolDecision::Deny { .. }
        ));
        let mut large_file_env = ready_env();
        large_file_env.any_large_existing_file = true;
        assert_eq!(
            evaluate_pre_tool(
                &cfg,
                &HookProvider::Gemini,
                &parse_tool_inspection(&HookProvider::Gemini, &edit_25),
                &large_file_env,
            ),
            PreToolDecision::Allow
        );
    }
}
