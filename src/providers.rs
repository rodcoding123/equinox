use crate::brain;
use crate::config::{EquinoxConfig, which_binary};
use crate::db::Db;
use crate::llm::LocalEngineManager;
use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderStatus {
    pub id: String,
    pub label: String,
    pub kind: String, // "subscription_cli" | "local_engine"
    pub installed: bool,
    pub binary_path: Option<String>,
    pub version: Option<String>,
    pub mcp_capable: bool,
}

pub async fn detect_providers(cfg: &EquinoxConfig) -> Vec<ProviderStatus> {
    let specs = vec![
        ("claude", "Claude Code (Max/Pro)", cfg.providers.claude_bin.clone()),
        ("codex", "Codex CLI (Pro/Plus)", cfg.providers.codex_bin.clone()),
        ("gemini", "Gemini CLI / AGY", cfg.providers.gemini_bin.clone()),
    ];

    let mut out = Vec::new();
    for (id, label, bin_name) in specs {
        let path = if id == "gemini" {
            which_binary("agy").or_else(|| which_binary(&bin_name))
        } else {
            which_binary(&bin_name)
        };
        let version = if let Some(ref p) = path {
            probe_cli_version(p).await
        } else {
            None
        };
        out.push(ProviderStatus {
            id: id.to_string(),
            label: label.to_string(),
            kind: "subscription_cli".to_string(),
            installed: path.is_some(),
            binary_path: path.map(|p| p.to_string_lossy().to_string()),
            version,
            mcp_capable: true,
        });
    }
    out
}

async fn probe_cli_version(bin: &PathBuf) -> Option<String> {
    let mut cmd = build_os_command(bin, &["--version"]);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let fut = cmd.output();
    let res = tokio::time::timeout(Duration::from_secs(4), fut).await.ok()?.ok()?;
    let text = if !res.stdout.is_empty() {
        String::from_utf8_lossy(&res.stdout).to_string()
    } else {
        String::from_utf8_lossy(&res.stderr).to_string()
    };
    text.lines().next().map(|l| l.trim().to_string()).filter(|s| !s.is_empty())
}

// agy 1.6 parses the token following -p as a required prompt. Stream a single
// JSON-encoded user event instead, keeping long/private prompts out of argv.
fn agy_args(accept_edits: bool) -> Vec<&'static str> {
    let mut args = vec!["--input-format", "stream-json", "--output-format", "stream-json"];
    if accept_edits {
        args.extend(["--mode", "accept-edits"]);
    }
    args
}

fn agy_input(prompt: &str) -> String {
    let event = json!({"event":"user","message":{"content":prompt}});
    format!("{event}\n")
}

fn agy_response(stream: &str) -> Result<String> {
    let mut response = None;
    for line in stream.lines().filter(|s| !s.trim().is_empty()) {
        let evt: serde_json::Value = serde_json::from_str(line).context("JSONL inválido do Antigravity")?;
        if evt["event"] != "result" {
            continue;
        }
        let result = &evt["result"];
        if response.is_some() || result["status"] != "SUCCESS" {
            return Err(anyhow!("Resultado ambíguo ou falha do Antigravity"));
        }
        response = Some(result["response"].as_str().filter(|s| !s.trim().is_empty())
            .context("Resposta vazia do Antigravity")?.to_owned());
    }
    response.context("Antigravity não confirmou o fim do turno")
}

/// Builds CLI arguments for `run_subscription_cli` WITHOUT embedding the prompt on the command line
/// (the prompt is ALWAYS piped over `stdin` so Windows `cmd.exe`'s 8,191-char limit is never hit!).
fn build_subscription_cli_args(
    provider: &str,
    is_agy: bool,
    cwd: Option<&str>,
) -> Result<Vec<String>> {
    match provider {
        "claude" => Ok(vec![
            "-p".into(),
            "--permission-mode".into(),
            "acceptEdits".into(),
            "--output-format".into(),
            "text".into(),
        ]),
        "codex" => {
            let mut args = vec![
                "exec".into(),
                "-s".into(),
                "workspace-write".into(),
                "--skip-git-repo-check".into(),
            ];
            // H21-01: Preserve canonical directory paths verbatim (NEVER trim leading/trailing
            // whitespace!) so provider execution always targets the exact preflight-validated dir.
            if let Some(dir) = cwd.filter(|d| !d.is_empty()) {
                if !std::path::Path::new(dir).is_dir() {
                    return Err(anyhow!("Diretório de trabalho isolado não existe para Codex: `{dir}`"));
                }
                args.push("-C".into());
                args.push(dir.to_string());
            }
            args.push("-".into()); // Read full prompt from stdin (zero command-line length limit!)
            Ok(args)
        }
        "gemini" => {
            if is_agy {
                Ok(agy_args(true).into_iter().map(String::from).collect())
            } else {
                Ok(vec!["-p".into(), String::new()])
            }
        }
        other => Err(anyhow!("Unsupported subscription CLI provider: {other}")),
    }
}

/// Codex R36 P1 #4: Prepared subscription CLI invocation metadata so workspace-mutating peer and
/// escalation executors can run the exact same CLI through the supervised process engine (Windows
/// atomic Job Object / Linux `PR_SET_CHILD_SUBREAPER` + unbounded reaper holding `exec_lease`)!
pub struct PreparedSubscriptionCli {
    pub bin_path: std::path::PathBuf,
    pub args: Vec<String>,
    pub cwd: Option<std::path::PathBuf>,
    pub stdin_payload: String,
    pub is_agy: bool,
}

pub fn prepare_subscription_cli(
    cfg: &EquinoxConfig,
    provider: &str,
    prompt: &str,
    cwd: Option<&str>,
) -> Result<PreparedSubscriptionCli> {
    let (bin_path, is_agy) = match provider {
        "claude" => (
            which_binary(&cfg.providers.claude_bin).ok_or_else(|| {
                anyhow!("Provider CLI `{}` not found on PATH. Install it or update ~/.equinox/config.toml.", cfg.providers.claude_bin)
            })?,
            false,
        ),
        "codex" => (
            which_binary(&cfg.providers.codex_bin).ok_or_else(|| {
                anyhow!("Provider CLI `{}` not found on PATH. Install it or update ~/.equinox/config.toml.", cfg.providers.codex_bin)
            })?,
            false,
        ),
        "gemini" => {
            if let Some(p) = which_binary("agy") {
                (p, true)
            } else if let Some(p) = which_binary(&cfg.providers.gemini_bin) {
                (p, false)
            } else {
                return Err(anyhow!(
                    "CLI `agy`/`{}` não encontrado no PATH. Para delegar ao Antigravity sem CLI, use `equinox_spawn_session(target_provider=\"gemini\")` (roteia via Relay Daemon do App) ou instale `agy`.",
                    cfg.providers.gemini_bin
                ));
            }
        }
        other => return Err(anyhow!("Unsupported subscription CLI provider: {other}")),
    };

    let raw_args = build_subscription_cli_args(provider, is_agy, cwd)?;
    // Codex R37 P2 #7: Apply exact Windows extensionless-shim + `.ps1` wrapper resolution so
    // supervised peer/escalation execution preserves full parity with `build_os_command`!
    let (bin_path, args) = resolve_windows_cli_invocation(&bin_path, &raw_args);
    // H21-01: Preserve verbatim `cwd` without trimming whitespace so a validated checkout
    // whose name contains leading/trailing spaces can NEVER execute inside a sibling directory!
    let canonical_cwd = if let Some(dir) = cwd.filter(|d| !d.is_empty()) {
        let p = std::path::Path::new(dir);
        if !p.is_dir() {
            return Err(anyhow!(
                "Diretório de trabalho isolado ausente para `{provider}`: `{dir}` (abortado para não herdar CWD do daemon)."
            ));
        }
        let canon = std::fs::canonicalize(p).map_err(|e| {
            anyhow!("Falha ao canonicalizar diretório de trabalho `{dir}` para `{provider}`: {e}")
        })?;
        Some(canon)
    } else {
        None
    };

    let stdin_payload = if is_agy {
        agy_input(prompt)
    } else {
        prompt.to_string()
    };

    Ok(PreparedSubscriptionCli {
        bin_path,
        args,
        cwd: canonical_cwd,
        stdin_payload,
        is_agy,
    })
}

pub fn parse_subscription_cli_output(
    provider: &str,
    is_agy: bool,
    ok: bool,
    stdout: String,
    stderr: String,
) -> Result<String> {
    if !ok {
        return Err(anyhow!(
            "Provider `{provider}` exited with error: {}",
            if !stderr.is_empty() { stderr } else { stdout }
        ));
    }
    if is_agy {
        return agy_response(&stdout);
    }
    Ok(if !stdout.is_empty() { stdout } else { stderr })
}

pub async fn run_subscription_cli(
    cfg: &EquinoxConfig,
    provider: &str,
    prompt: &str,
    cwd: Option<&str>,
) -> Result<String> {
    let prep = prepare_subscription_cli(cfg, provider, prompt, cwd)?;
    let arg_refs: Vec<&str> = prep.args.iter().map(String::as_str).collect();
    let mut cmd = build_os_command(&prep.bin_path, &arg_refs);
    if let Some(canon) = prep.cwd.as_ref() {
        cmd.current_dir(canon);
    }

    let (ok, stdout, stderr) = spawn_and_pipe_stdin(cmd, &prep.stdin_payload, 360)
        .await
        .map_err(|e| anyhow!("Provider `{provider}` falhou: {e}"))?;

    parse_subscription_cli_output(provider, prep.is_agy, ok, stdout, stderr)
}

struct TempSandboxGuard(std::path::PathBuf);
impl Drop for TempSandboxGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Strictly isolated, tool-disabled, hook-disabled READ-ONLY subscription CLI runner for adversarial peer reviews.
/// Guarantees peer reviewers CANNOT mutate files, invoke hooks/MCP tools, persist sessions, or access the repo cwd.
/// Fails closed on any provider whose CLI does not guarantee tool-disabled/read-only isolation.
fn build_readonly_review_cli_args(
    provider: &str,
    _is_agy: bool,
    sandbox_dir: &str,
    empty_mcp_cfg: Option<&str>,
) -> Result<Vec<String>> {
    match provider {
        "claude" => {
            let mut args = vec![
                "-p".into(),
                "--safe-mode".into(),
                "--setting-sources".into(),
                String::new(),
                "--tools".into(),
                String::new(),
                "--strict-mcp-config".into(),
                "--permission-mode".into(),
                "plan".into(),
                "--no-session-persistence".into(),
                "--disable-slash-commands".into(),
                "--output-format".into(),
                "text".into(),
            ];
            if let Some(mcp_path) = empty_mcp_cfg {
                args.push("--mcp-config".into());
                args.push(mcp_path.to_string());
            }
            Ok(args)
        }
        "codex" => Ok(vec![
            "exec".into(),
            "-s".into(),
            "read-only".into(),
            "--ephemeral".into(),
            "--ignore-user-config".into(),
            "--skip-git-repo-check".into(),
            "-C".into(),
            sandbox_dir.to_string(),
            "-".into(),
        ]),
        "gemini" => Err(anyhow!(
            "Revisão adversarial isolada recusou `gemini` (fail-closed): CLI Gemini/AGY não expõe isolamento tool-disabled/no-MCP verificado. Use Claude, Codex ou GPU local."
        )),
        other => Err(anyhow!("Unsupported read-only review provider: {other}")),
    }
}

pub fn available_review_peers(cfg: &EquinoxConfig, exclude_author: Option<&str>) -> Vec<String> {
    let excl = exclude_author
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let mut out = Vec::new();
    if excl != "claude" && which_binary(&cfg.providers.claude_bin).is_some() {
        out.push("claude".to_string());
    }
    if excl != "codex" && which_binary(&cfg.providers.codex_bin).is_some() {
        out.push("codex".to_string());
    }
    // Fail-closed: generic `gemini`/`agy` CLI is NOT included until verified tool-disabled + no-MCP flags exist.
    out
}

pub async fn run_readonly_review_cli(
    cfg: &EquinoxConfig,
    provider: &str,
    prompt: &str,
    _cwd: Option<&str>,
    timeout_secs: u64,
) -> Result<String> {
    let (bin_path, is_agy) = match provider {
        "claude" => (
            which_binary(&cfg.providers.claude_bin)
                .ok_or_else(|| anyhow!("CLI `{}` não encontrado no PATH.", cfg.providers.claude_bin))?,
            false,
        ),
        "codex" => (
            which_binary(&cfg.providers.codex_bin)
                .ok_or_else(|| anyhow!("CLI `{}` não encontrado no PATH.", cfg.providers.codex_bin))?,
            false,
        ),
        "gemini" => {
            return Err(anyhow!(
                "Revisão adversarial isolada recusou `gemini` (fail-closed): CLI sem modo tool-disabled/no-MCP verificado."
            ));
        }
        other => return Err(anyhow!("Unsupported read-only review provider: {other}")),
    };

    // Execute inside an empty ephemeral sandbox directory (NEVER the user's real repository!).
    // RAII TempSandboxGuard ensures cleanup even on timeout, async cancellation, or panic.
    let sandbox_dir = std::env::temp_dir().join(format!("eq_review_sandbox_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&sandbox_dir).context("Falha ao criar sandbox temporário de revisão")?;
    let _sandbox_guard = TempSandboxGuard(sandbox_dir.clone());
    let empty_mcp = sandbox_dir.join("empty_mcp.json");
    std::fs::write(&empty_mcp, r#"{"mcpServers":{}}"#).context("Falha ao gravar empty_mcp.json")?;
    let sandbox_str = sandbox_dir.to_string_lossy().to_string();
    let empty_mcp_str = empty_mcp.to_string_lossy().to_string();

    let args_owned = build_readonly_review_cli_args(
        provider,
        is_agy,
        &sandbox_str,
        if provider == "claude" { Some(empty_mcp_str.as_str()) } else { None },
    )?;
    let arg_refs: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let mut cmd = build_os_command(&bin_path, &arg_refs);
    cmd.current_dir(&sandbox_dir);

    let res = spawn_and_pipe_stdin(cmd, prompt, timeout_secs.clamp(15, 180)).await;
    drop(_sandbox_guard);

    let (ok, stdout, stderr) =
        res.map_err(|e| anyhow!("Read-only reviewer `{provider}` falhou: {e}"))?;

    if !ok {
        return Err(anyhow!(
            "Read-only reviewer `{provider}` retornou erro: {}",
            if !stderr.is_empty() { stderr } else { stdout }
        ));
    }

    Ok(if !stdout.is_empty() { stdout } else { stderr })
}

pub async fn ask_peer(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    target_provider: &str,
    caller_provider: &str,
    prompt: &str,
    scope: Option<&str>,
    cwd: Option<&str>,
) -> Result<(String, i64, i64)> {
    let digest = brain::build_compact_digest(db, scope, target_provider, 2200)
        .map(|d| d.markdown)
        .unwrap_or_default();

    let combined = format!(
        "{digest}\n---\n## Cross-Provider Peer Request (from `{caller_provider}`)\n{prompt}"
    );

    if target_provider == "local" {
        let messages = vec![
            json!({
                "role": "system",
                "content": "You are the Equinox Local Model Peer. Answer concisely, accurately, and practically using the shared context provided."
            }),
            json!({"role": "user", "content": combined}),
        ];
        let resp = engine
            .chat_loopback_only(&cfg.local_engine, &messages, None, 0.2, 2048)
            .await?;
        let local_tok = resp.prompt_tokens + resp.completion_tokens;
        let saved_tok = local_tok + 2500;
        // N-M03: Never log raw local-peer prompt text into the global cross-provider transit event bus!
        let _ = db.log_event(
            "local_private",
            "local",
            &format!("Peer ask: {caller_provider} -> local"),
            "local_peer_query (redacted for local privacy)",
            local_tok,
            saved_tok,
        );
        Ok((resp.content, local_tok, saved_tok))
    } else {
        let out = run_subscription_cli(cfg, target_provider, &combined, cwd).await?;
        let _ = db.log_event(
            "handoff",
            target_provider,
            &format!("Peer ask: {caller_provider} -> {target_provider}"),
            &prompt.chars().take(180).collect::<String>(),
            0,
            0,
        );
        Ok((out, 0, 0))
    }
}

/// Codex R37 P2 #7: Resolves Windows extensionless npm shims (`.exe`/`.cmd`/`.bat`/`.ps1`) AND
/// `.ps1` wrappers (preferring sibling `.cmd`, else `powershell -NoProfile -ExecutionPolicy Bypass -File`)
/// identically across both `build_os_command` and supervised `prepare_subscription_cli`!
pub fn resolve_windows_cli_invocation(
    bin: &std::path::Path,
    args: &[String],
) -> (PathBuf, Vec<String>) {
    if !cfg!(windows) {
        return (bin.to_path_buf(), args.to_vec());
    }
    let resolved = if bin.extension().is_none() {
        [".exe", ".cmd", ".bat", ".ps1"]
            .iter()
            .map(|e| PathBuf::from(format!("{}{e}", bin.to_string_lossy())))
            .find(|p| p.is_file())
            .unwrap_or_else(|| bin.to_path_buf())
    } else {
        bin.to_path_buf()
    };

    let ext = resolved
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    if ext == "ps1" {
        let cmd_sibling = resolved.with_extension("cmd");
        if cmd_sibling.is_file() {
            return (cmd_sibling, args.to_vec());
        }
        let ps_bin = which_binary("powershell").unwrap_or_else(|| PathBuf::from("powershell.exe"));
        let mut ps_args = vec![
            "-NoProfile".to_string(),
            "-ExecutionPolicy".to_string(),
            "Bypass".to_string(),
            "-File".to_string(),
            resolved.to_string_lossy().to_string(),
        ];
        ps_args.extend(args.iter().cloned());
        return (ps_bin, ps_args);
    }

    (resolved, args.to_vec())
}

fn build_os_command(bin: &PathBuf, args: &[&str]) -> Command {
    let owned_args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    let (resolved, final_args) = resolve_windows_cli_invocation(bin, &owned_args);
    let ext = resolved
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    if cfg!(windows) && (ext == "cmd" || ext == "bat") {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(&resolved);
        c.args(&final_args);
        c
    } else {
        let mut c = Command::new(&resolved);
        c.args(&final_args);
        c
    }
}

// ============================================================================
// EQUINOX v5.13.0 — HYBRID CLOUD PROVIDER BENCHMARKING (CLAUDE / CODEX / GEMINI)
// Zero extra API keys: invokes user's own connected subscription CLIs in ultra-lean
// isolated mode (no MCP bloat, no session persistence, no disk edits, stdin piping).
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudBenchmarkTarget {
    /// Canonical Arena target ID: "claude/sonnet", "codex/gpt-6.3-astra:low", "gemini/gemini-2.5-pro"
    pub id: String,
    /// "claude" | "codex" | "gemini"
    pub provider: String,
    pub provider_label: String,
    pub model: String,
    pub display_label: String,
    pub installed: bool,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    pub note_pt: String,
}

#[derive(Debug, Clone)]
pub struct CloudPromptResult {
    pub content: String,
    pub duration_ms: u64,
    pub tokens_per_sec: f32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub est_cost_usd: f64,
    pub resolved_model: Option<String>,
}

/// Parses a cloud Arena model ID (`claude/<model>`, `codex/<model>[:effort]`, `gemini/<model>`).
/// Returns `None` for Ollama local models.
pub fn parse_cloud_target(raw: &str) -> Option<(String, String, Option<String>)> {
    let trimmed = raw.trim();
    let (prov_raw, rest) = trimmed.split_once('/')?;
    let prov = prov_raw.trim().to_ascii_lowercase();
    if !matches!(prov.as_str(), "claude" | "codex" | "gemini") {
        return None;
    }
    let rest = rest.trim();
    if rest.is_empty() {
        return None;
    }
    if prov == "codex" {
        if let Some((m, eff)) = rest.rsplit_once(':') {
            let eff_l = eff.trim().to_ascii_lowercase();
            if matches!(eff_l.as_str(), "low" | "medium" | "high" | "xhigh") {
                return Some((prov, m.trim().to_string(), Some(eff_l)));
            }
        }
    }
    Some((prov, rest.to_string(), None))
}

fn read_codex_configured_model() -> Option<String> {
    let home = dirs::home_dir()?;
    let raw = std::fs::read_to_string(home.join(".codex").join("config.toml")).ok()?;
    for line in raw.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("model") {
            let rest = rest.trim();
            if let Some(val) = rest.strip_prefix('=') {
                let clean = val.trim().trim_matches('"').trim_matches('\'').trim();
                if !clean.is_empty() && !clean.contains(' ') {
                    return Some(clean.to_string());
                }
            }
        }
    }
    None
}

fn read_claude_opus_label() -> String {
    let Some(home) = dirs::home_dir() else {
        return "Opus".into();
    };
    let Ok(raw) = std::fs::read_to_string(home.join(".claude").join("settings.json")) else {
        return "Opus".into();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return "Opus".into();
    };
    v.get("env")
        .and_then(|e| e.get("ANTHROPIC_DEFAULT_OPUS_MODEL"))
        .and_then(|s| s.as_str())
        .map(|s| format!("Opus ({s})"))
        .unwrap_or_else(|| "Opus".into())
}

/// Fast (<2ms) discovery of all connected cloud provider benchmark targets using the user's own CLIs.
pub fn discover_cloud_benchmark_targets(cfg: &EquinoxConfig) -> Vec<CloudBenchmarkTarget> {
    let has_claude = which_binary(&cfg.providers.claude_bin).is_some();
    let has_codex = which_binary(&cfg.providers.codex_bin).is_some();
    let has_agy = which_binary("agy").is_some();
    let has_gemini = has_agy || which_binary(&cfg.providers.gemini_bin).is_some();

    let codex_default = read_codex_configured_model().unwrap_or_else(|| "gpt-5.4".to_string());
    let opus_label = read_claude_opus_label();

    let mut out = vec![
        CloudBenchmarkTarget {
            id: "claude/haiku".into(),
            provider: "claude".into(),
            provider_label: "Claude Code".into(),
            model: "haiku".into(),
            display_label: "Claude Haiku".into(),
            installed: has_claude,
            reasoning_effort: None,
            note_pt: "Ultra-rápido (~1–2s · ~US$ 0.002/rodada) — ótimo baseline de velocidade".into(),
        },
        CloudBenchmarkTarget {
            id: "claude/sonnet".into(),
            provider: "claude".into(),
            provider_label: "Claude Code".into(),
            model: "sonnet".into(),
            display_label: "Claude Sonnet".into(),
            installed: has_claude,
            reasoning_effort: None,
            note_pt: "Equilíbrio principal de código (sem MCP/sessão)".into(),
        },
        CloudBenchmarkTarget {
            id: "claude/opus".into(),
            provider: "claude".into(),
            provider_label: "Claude Code".into(),
            model: "opus".into(),
            display_label: format!("Claude {opus_label}"),
            installed: has_claude,
            reasoning_effort: None,
            note_pt: "Teto de inteligência Claude Max (sem MCP/sessão)".into(),
        },
        CloudBenchmarkTarget {
            id: format!("codex/{codex_default}:low"),
            provider: "codex".into(),
            provider_label: "Codex CLI".into(),
            model: codex_default.clone(),
            display_label: format!("Codex {codex_default} (low)"),
            installed: has_codex,
            reasoning_effort: Some("low".into()),
            note_pt: "Seu modelo ativo no Codex em modo rápido (--ephemeral)".into(),
        },
        CloudBenchmarkTarget {
            id: format!("codex/{codex_default}:high"),
            provider: "codex".into(),
            provider_label: "Codex CLI".into(),
            model: codex_default.clone(),
            display_label: format!("Codex {codex_default} (high)"),
            installed: has_codex,
            reasoning_effort: Some("high".into()),
            note_pt: "Seu modelo ativo no Codex com raciocínio profundo (--ephemeral)".into(),
        },
    ];

    if codex_default != "gpt-5.4-mini" {
        out.push(CloudBenchmarkTarget {
            id: "codex/gpt-5.4-mini:low".into(),
            provider: "codex".into(),
            provider_label: "Codex CLI".into(),
            model: "gpt-5.4-mini".into(),
            display_label: "Codex gpt-5.4-mini".into(),
            installed: has_codex,
            reasoning_effort: Some("low".into()),
            note_pt: "Modelo leve da OpenAI para comparar custo-benefício com a GPU local".into(),
        });
    }

    out.push(CloudBenchmarkTarget {
        id: if has_agy { "gemini/gemini-4-hydrogen".into() } else { "gemini/gemini-2.5-flash".into() },
        provider: "gemini".into(),
        provider_label: if has_agy { "Antigravity CLI (agy)".into() } else { "Gemini CLI".into() },
        model: if has_agy { "gemini-4-hydrogen".into() } else { "gemini-2.5-flash".into() },
        display_label: if has_agy { "Antigravity Hydrogen".into() } else { "Gemini 2.5 Flash".into() },
        installed: has_gemini,
        reasoning_effort: None,
        note_pt: if has_agy {
            "Rápido via Antigravity CLI (`agy`) conectado".into()
        } else if has_gemini {
            "Rápido via Gemini CLI conectado".into()
        } else {
            "Instale `agy` (`irm https://antigravity.google/cli/install.ps1 | iex`) para medir Antigravity/Gemini na Arena".into()
        },
    });
    out.push(CloudBenchmarkTarget {
        id: if has_agy { "gemini/gemini-4-neon-xhigh".into() } else { "gemini/gemini-2.5-pro".into() },
        provider: "gemini".into(),
        provider_label: if has_agy { "Antigravity CLI (agy)".into() } else { "Gemini CLI".into() },
        model: if has_agy { "gemini-4-neon-xhigh".into() } else { "gemini-2.5-pro".into() },
        display_label: if has_agy { "Antigravity Neon XHigh".into() } else { "Gemini 2.5 Pro".into() },
        installed: has_gemini,
        reasoning_effort: None,
        note_pt: if has_agy {
            "Máxima inteligência via Antigravity CLI (`agy`) conectado".into()
        } else if has_gemini {
            "Máxima precisão via Gemini CLI conectado".into()
        } else {
            "Instale `agy` (`irm https://antigravity.google/cli/install.ps1 | iex`) para medir Antigravity/Gemini na Arena".into()
        },
    });

    out
}

/// Runs a single isolated, zero-bloat benchmark prompt against a connected subscription CLI
/// (`claude/<model>`, `codex/<model>[:effort]`, or `gemini/<model>`).
pub async fn run_arena_cloud_prompt(
    cfg: &EquinoxConfig,
    target_id: &str,
    prompt: &str,
) -> Result<CloudPromptResult> {
    let (provider, model, effort) = parse_cloud_target(target_id)
        .ok_or_else(|| anyhow!("Alvo de nuvem inválido: `{target_id}`"))?;

    match provider.as_str() {
        "claude" => run_claude_arena_prompt(cfg, &model, prompt).await,
        "codex" => run_codex_arena_prompt(cfg, &model, effort.as_deref(), prompt).await,
        "gemini" => run_gemini_arena_prompt(cfg, &model, prompt).await,
        _ => Err(anyhow!("Provedor não suportado: {provider}")),
    }
}

async fn spawn_and_pipe_stdin(
    mut cmd: Command,
    stdin_payload: &str,
    timeout_secs: u64,
) -> Result<(bool, String, String)> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().context("Falha ao iniciar CLI do provedor")?;
    let payload_bytes = stdin_payload.as_bytes().to_vec();

    // Enforce one strict timeout covering BOTH stdin delivery AND child completion, killing on drop/timeout.
    let output = tokio::time::timeout(Duration::from_secs(timeout_secs), async {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&payload_bytes).await;
            let _ = stdin.shutdown().await;
        }
        child.wait_with_output().await
    })
    .await
    .map_err(|_| anyhow!("Timeout após {timeout_secs}s na chamada do provedor (processo encerrado)"))?
    .context("Falha aguardando saída do CLI do provedor")?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Ok((output.status.success(), stdout, stderr))
}

async fn run_claude_arena_prompt(
    cfg: &EquinoxConfig,
    model: &str,
    prompt: &str,
) -> Result<CloudPromptResult> {
    let bin_path = which_binary(&cfg.providers.claude_bin)
        .ok_or_else(|| anyhow!("Claude CLI (`{}`) não encontrado no PATH.", cfg.providers.claude_bin))?;

    // Empty MCP config temp file ensures zero MCP schema bloat (cuts ~300k -> ~600 input tokens!)
    let mcp_tmp = std::env::temp_dir().join(format!("eq_empty_mcp_{}.json", Uuid::new_v4().simple()));
    let _ = std::fs::write(&mcp_tmp, r#"{"mcpServers":{}}"#);
    let mcp_path_s = mcp_tmp.to_string_lossy().to_string();

    let sys_prompt = "Responda de forma direta, técnica e rigorosa seguindo exatamente o formato pedido. Nunca inclua preâmbulos desnecessários.";
    let mut args = vec![
        "-p",
        "--tools",
        "",
        "--no-session-persistence",
        "--disable-slash-commands",
        "--setting-sources",
        "",
        "--strict-mcp-config",
        "--mcp-config",
        &mcp_path_s,
        "--system-prompt",
        sys_prompt,
        "--output-format",
        "json",
    ];
    if !model.is_empty() && model != "default" {
        args.push("--model");
        args.push(model);
    }

    let t0 = Instant::now();
    let cmd = build_os_command(&bin_path, &args);
    let res = spawn_and_pipe_stdin(cmd, prompt, 110).await;
    let _ = std::fs::remove_file(&mcp_tmp);

    let (ok, stdout, stderr) = res?;
    let wall_ms = t0.elapsed().as_millis().max(1) as u64;
    // M38-07: Benchmark Claude runner MUST reject nonzero exit status even when stdout contains a
    // parseable result object!
    if !ok {
        let detail = parse_claude_json_output(&stdout, wall_ms)
            .map(|r| r.content)
            .unwrap_or_else(|e| {
                if !stderr.trim().is_empty() {
                    stderr.clone()
                } else if !stdout.trim().is_empty() {
                    format!("{e}; {stdout}")
                } else {
                    e.to_string()
                }
            });
        return Err(anyhow!(
            "Claude CLI falhou (exit != 0): {}",
            detail.chars().take(240).collect::<String>()
        ));
    }

    parse_claude_json_output(&stdout, wall_ms)
}

fn push_json_objects_recursive(val: serde_json::Value, out: &mut Vec<serde_json::Value>) {
    match val {
        serde_json::Value::Object(_) => out.push(val),
        serde_json::Value::Array(items) => {
            for item in items {
                push_json_objects_recursive(item, out);
            }
        }
        _ => {}
    }
}

/// M35-05 + M36-06 + L40-02: Strictly parses top-level complete JSON values from Claude
/// `--output-format json` stdout using `serde_json::StreamDeserializer` WITHOUT skipping into
/// nested braces on parse error, returning `(objects, is_standalone_single_object)` where
/// `is_standalone_single_object` is `true` ONLY when stdout contains exactly ONE top-level JSON
/// Object (NEVER arrays like `[{"result":"legacy"}]` or scalar+object streams!).
fn extract_claude_json_objects_strict(stdout: &str) -> Result<(Vec<serde_json::Value>, bool)> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("Saída JSON vazia do Claude CLI"));
    }
    let mut out = Vec::new();
    let mut top_level_count = 0usize;
    let mut single_top_level_is_object = false;
    let stream = serde_json::Deserializer::from_str(trimmed).into_iter::<serde_json::Value>();
    for item in stream {
        match item {
            Ok(val) => {
                top_level_count += 1;
                if top_level_count == 1 {
                    single_top_level_is_object = val.is_object();
                }
                push_json_objects_recursive(val, &mut out);
            }
            Err(e) => {
                return Err(anyhow!(
                    "Stream JSON malformado ou truncado do Claude CLI: {e}"
                ));
            }
        }
    }
    if out.is_empty() {
        return Err(anyhow!("Saída JSON do Claude CLI sem objetos válidos"));
    }
    Ok((out, top_level_count == 1 && single_top_level_is_object))
}

fn find_claude_explicit_error(objs: &[serde_json::Value]) -> Option<String> {
    for val in objs {
        if let Some(is_err_val) = val.get("is_error") {
            match is_err_val.as_bool() {
                Some(true) => {
                    let msg = val
                        .get("result")
                        .or_else(|| val.get("error"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("Erro retornado pelo Claude CLI");
                    return Some(msg.to_string());
                }
                Some(false) => {}
                None => {
                    // M37-04: Reject non-boolean `is_error` fields (e.g. `{"is_error":"true",...}`)!
                    return Some(format!(
                        "Campo `is_error` inválido (não-booleano) no envelope do Claude CLI: {is_err_val}"
                    ));
                }
            }
        }
        if val.get("type").and_then(|v| v.as_str()) == Some("error") {
            let msg = val
                .get("message")
                .or_else(|| val.pointer("/error/message"))
                .or_else(|| val.get("result"))
                .and_then(|v| v.as_str())
                .unwrap_or("Erro retornado pelo Claude CLI");
            return Some(msg.to_string());
        }
    }
    None
}

/// M38-07 + M39-08: Identifies whether a Claude JSON object is an eligible terminal result
/// envelope:
/// - In multi-object streams (`allow_legacy_untyped == false`), ONLY explicitly typed
///   `"type": "result"` envelopes are accepted!
/// - In single-object outputs (`allow_legacy_untyped == true`), legacy untyped `{"result": "..."}`
///   envelopes without `"type"` are also permitted.
/// Non-result event objects (`"type": "assistant"`, `"type": 123`, etc.) are NEVER accepted!
fn is_claude_result_envelope(v: &serde_json::Value, allow_legacy_untyped: bool) -> bool {
    match v.get("type") {
        Some(t) => t.as_str() == Some("result"),
        None => allow_legacy_untyped && v.get("result").is_some(),
    }
}

/// M35-05 + M36-06 + M37-04 + CL-L37-04 + M38-07 + M39-08: Single-pass strict Claude
/// `--output-format json` parser:
/// - Parses top-level complete JSON values strictly ONCE (no double parsing, no nested-brace skip)
/// - Rejects explicit error envelopes AND malformed non-boolean `is_error` fields
/// - Rejects ANY result-carrying envelope (`"type":"result"` OR untyped object carrying `"result"`)
///   whose `"result"` is null, empty, or non-string (stopping trailing `{"result":null}` concealers!)
/// - Requires explicit `"type":"result"` in multi-object streams (restricting legacy untyped
///   compatibility strictly to standalone single-object outputs!)
/// - Extracts BOTH `content` and `session_id` strictly from the SAME validated result envelope!
fn parse_claude_structured_envelope(
    stdout: &str,
    wall_ms: u64,
) -> Result<(CloudPromptResult, Option<String>)> {
    let (objs, is_standalone_single_object) = extract_claude_json_objects_strict(stdout)?;
    if let Some(err_msg) = find_claude_explicit_error(&objs) {
        return Err(anyhow!("{err_msg}"));
    }
    let allow_legacy_untyped = is_standalone_single_object;
    for v in &objs {
        let declares_result_field =
            v.get("type").and_then(|t| t.as_str()) == Some("result")
                || (v.get("type").is_none() && v.get("result").is_some());
        if declares_result_field {
            let valid_str = v
                .get("result")
                .and_then(|r| r.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            if !valid_str {
                return Err(anyhow!(
                    "Envelope `result` do Claude CLI contém resultado nulo, vazio ou não-textual"
                ));
            }
        }
    }
    let val = objs
        .iter()
        .rev()
        .find(|v| {
            is_claude_result_envelope(v, allow_legacy_untyped)
                && v.get("result")
                    .and_then(|r| r.as_str())
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false)
        })
        .ok_or_else(|| anyhow!("Saída JSON do Claude CLI sem envelope `result` terminal válido"))?;

    let content = val
        .get("result")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let session_id = val
        .get("session_id")
        .and_then(|s| s.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(String::from);
    let api_ms = val
        .get("duration_api_ms")
        .and_then(|v| v.as_u64())
        .filter(|&m| m > 0)
        .unwrap_or(wall_ms);
    let usage = val.get("usage");
    let in_tok = usage
        .map(|u| {
            u.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0)
                + u.get("cache_creation_input_tokens").and_then(|v| v.as_u64()).unwrap_or(0)
                + u.get("cache_read_input_tokens").and_then(|v| v.as_u64()).unwrap_or(0)
        })
        .unwrap_or(0);
    let out_tok = usage
        .and_then(|u| u.get("output_tokens"))
        .and_then(|v| v.as_u64())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| (content.len() as u64 / 4).max(1));
    let est_cost_usd = val
        .get("total_cost_usd")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let resolved_model = val
        .get("modelUsage")
        .and_then(|m| m.as_object())
        .and_then(|obj| obj.keys().next().cloned());
    let tps = (out_tok as f64 / (api_ms as f64 / 1000.0).max(0.05)) as f32;

    Ok((
        CloudPromptResult {
            content,
            duration_ms: wall_ms,
            tokens_per_sec: tps,
            input_tokens: in_tok,
            output_tokens: out_tok,
            est_cost_usd,
            resolved_model,
        },
        session_id,
    ))
}

pub fn parse_claude_json_output(stdout: &str, wall_ms: u64) -> Result<CloudPromptResult> {
    parse_claude_structured_envelope(stdout, wall_ms).map(|(res, _)| res)
}

async fn run_codex_arena_prompt(
    cfg: &EquinoxConfig,
    model: &str,
    effort: Option<&str>,
    prompt: &str,
) -> Result<CloudPromptResult> {
    let bin_path = which_binary(&cfg.providers.codex_bin)
        .ok_or_else(|| anyhow!("Codex CLI (`{}`) não encontrado no PATH.", cfg.providers.codex_bin))?;

    let empty_dir = std::env::temp_dir().join("equinox_bench_cwd");
    let _ = std::fs::create_dir_all(&empty_dir);
    let empty_dir_s = empty_dir.to_string_lossy().to_string();

    let out_tmp = std::env::temp_dir().join(format!("eq_codex_out_{}.txt", Uuid::new_v4().simple()));
    let out_tmp_s = out_tmp.to_string_lossy().to_string();

    let effort_cfg = format!("model_reasoning_effort={}", effort.unwrap_or("low"));
    let mut args = vec![
        "exec",
        "-C",
        &empty_dir_s,
        "--ephemeral",
        "--ignore-user-config",
        "--ignore-rules",
        "--skip-git-repo-check",
        "--sandbox",
        "read-only",
        "-c",
        &effort_cfg,
        "--json",
        "-o",
        &out_tmp_s,
    ];
    if !model.is_empty() && model != "default" {
        args.push("-m");
        args.push(model);
    }
    args.push("-");

    let full_prompt = format!(
        "INSTRUÇÃO ESTRITA: Responda apenas com o conteúdo solicitado sem usar ferramentas, sem ler disco e sem texto introdutório.\n\n{prompt}"
    );

    let t0 = Instant::now();
    let cmd = build_os_command(&bin_path, &args);
    let (ok, stdout, stderr) = spawn_and_pipe_stdin(cmd, &full_prompt, 120).await?;
    let wall_ms = t0.elapsed().as_millis().max(1) as u64;

    let file_msg = std::fs::read_to_string(&out_tmp).ok();
    let _ = std::fs::remove_file(&out_tmp);

    // M38-07: Benchmark Codex runner rejects nonzero exit status AND malformed/incomplete JSONL!
    if !ok {
        return Err(anyhow!(
            "Codex CLI falhou (exit != 0): {}",
            if !stderr.trim().is_empty() { stderr } else { stdout }
                .chars()
                .take(240)
                .collect::<String>()
        ));
    }
    parse_codex_jsonl_output(&stdout, file_msg.as_deref(), model, wall_ms)
}

#[derive(Debug, Clone)]
struct ParsedCodexJsonl {
    content: String,
    thread_id: Option<String>,
    input_tokens: u64,
    output_tokens: u64,
}

/// M37-04 + M38-07: Single strict Codex `--json` JSONL parser shared by BOTH autonomous execution
/// AND benchmark runs:
/// - Rejects ANY malformed or non-object JSONL line (zero silent skipping!)
/// - Rejects explicit stream errors (`error` | `turn.failed`)
/// - Rejects conflicting/mixed `thread_id` values across lines (or non-string `thread_id`)
/// - Enforces final-turn terminal completion (`turn.completed` MUST close the final turn — an
///   `agent_message` without `turn.completed`, OR a completed turn followed by an unfinished turn,
///   is strictly rejected!)
fn parse_codex_structured_jsonl(
    stdout: &str,
    last_msg_file: Option<&str>,
) -> Result<ParsedCodexJsonl> {
    let mut thread_id: Option<String> = None;
    let mut saw_any_turn_completed = false;
    let mut last_turn_completed = false;
    let mut current_turn_msg: Option<String> = None;
    let mut completed_turn_msg = String::new();
    let mut input_tokens = 0u64;
    let mut output_tokens = 0u64;

    for raw_line in stdout.lines() {
        let t = raw_line.trim();
        if t.is_empty() {
            continue;
        }
        let val: serde_json::Value = match serde_json::from_str::<serde_json::Value>(t) {
            Ok(v) if v.is_object() => v,
            Ok(_) => {
                return Err(anyhow!("Linha JSONL não-objeto na saída do Codex CLI"));
            }
            Err(e) => {
                return Err(anyhow!("Linha JSONL malformada do Codex CLI: {e}"));
            }
        };
        if let Some(tid_val) = val.get("thread_id") {
            if !tid_val.is_null() {
                let Some(tid_str) = tid_val.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    return Err(anyhow!(
                        "Campo `thread_id` inválido no stream JSONL do Codex CLI: {tid_val}"
                    ));
                };
                match thread_id.as_deref() {
                    None => thread_id = Some(tid_str.to_string()),
                    Some(existing) if existing == tid_str => {}
                    Some(existing) => {
                        return Err(anyhow!(
                            "Conflito de `thread_id` no stream JSONL do Codex CLI: `{existing}` vs `{tid_str}`"
                        ));
                    }
                }
            }
        }
        match val.get("type").and_then(|s| s.as_str()) {
            Some("error") | Some("turn.failed") => {
                let typ = val.get("type").and_then(|s| s.as_str()).unwrap_or("error");
                let msg = val
                    .get("message")
                    .or_else(|| val.pointer("/error/message"))
                    .and_then(|m| m.as_str())
                    .unwrap_or(typ);
                return Err(anyhow!("{msg}"));
            }
            Some("thread.started") => {
                if saw_any_turn_completed {
                    last_turn_completed = false;
                }
            }
            Some("turn.started") => {
                last_turn_completed = false;
                current_turn_msg = None;
                // M39-08 + CL-L39-04: Clear previous turn's completed output at new-turn boundary
                // so a subsequent turn without an agent_message can NEVER return stale output!
                completed_turn_msg.clear();
            }
            Some("item.started") => {
                last_turn_completed = false;
            }
            Some("item.completed") => {
                last_turn_completed = false;
                if val
                    .get("item")
                    .and_then(|i| i.get("type"))
                    .and_then(|s| s.as_str())
                    == Some("agent_message")
                {
                    if let Some(txt) = val
                        .get("item")
                        .and_then(|i| i.get("text"))
                        .and_then(|s| s.as_str())
                    {
                        current_turn_msg = Some(txt.to_string());
                    }
                }
            }
            Some("turn.completed") => {
                saw_any_turn_completed = true;
                last_turn_completed = true;
                // M39-08 + CL-L39-04: Always replace completed turn message with THIS turn's output!
                completed_turn_msg = current_turn_msg.take().unwrap_or_default();
                if let Some(u) = val.get("usage") {
                    input_tokens += u.get("input_tokens").and_then(|n| n.as_u64()).unwrap_or(0);
                    output_tokens += u.get("output_tokens").and_then(|n| n.as_u64()).unwrap_or(0);
                }
            }
            _ => {}
        }
    }

    if !saw_any_turn_completed || !last_turn_completed {
        return Err(anyhow!(
            "Codex encerrou sem evidência terminal `turn.completed` no turno final"
        ));
    }

    let content = last_msg_file
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or(completed_turn_msg);
    if content.trim().is_empty() {
        return Err(anyhow!(
            "Codex concluiu `turn.completed` sem resposta textual no turno final"
        ));
    }

    Ok(ParsedCodexJsonl {
        content,
        thread_id,
        input_tokens,
        output_tokens,
    })
}

pub fn parse_codex_jsonl_output(
    stdout: &str,
    last_msg_file: Option<&str>,
    model: &str,
    wall_ms: u64,
) -> Result<CloudPromptResult> {
    let parsed = parse_codex_structured_jsonl(stdout, last_msg_file)?;
    let input_tokens = parsed.input_tokens;
    let output_tokens = if parsed.output_tokens == 0 {
        (parsed.content.len() as u64 / 4).max(1)
    } else {
        parsed.output_tokens
    };

    // Honest API-equivalent list pricing estimate (mini vs flagship)
    let is_mini = model.to_ascii_lowercase().contains("mini");
    let (in_rate, out_rate) = if is_mini { (0.60, 2.40) } else { (2.50, 10.0) };
    let est_cost_usd =
        (input_tokens as f64 / 1_000_000.0) * in_rate + (output_tokens as f64 / 1_000_000.0) * out_rate;
    let tps = (output_tokens as f64 / (wall_ms as f64 / 1000.0).max(0.05)) as f32;

    Ok(CloudPromptResult {
        content: parsed.content,
        duration_ms: wall_ms,
        tokens_per_sec: tps,
        input_tokens,
        output_tokens,
        est_cost_usd,
        resolved_model: if model.is_empty() { None } else { Some(model.to_string()) },
    })
}

async fn run_gemini_arena_prompt(
    cfg: &EquinoxConfig,
    model: &str,
    prompt: &str,
) -> Result<CloudPromptResult> {
    // Prefer official Antigravity CLI (`agy`) if installed; fallback to `gemini` CLI.
    let (bin_path, is_agy) = if let Some(p) = which_binary("agy") {
        (p, true)
    } else if let Some(p) = which_binary(&cfg.providers.gemini_bin) {
        (p, false)
    } else {
        return Err(anyhow!(
            "Nenhum CLI Antigravity/Gemini (`agy` ou `{}`) encontrado no PATH. Instale com `irm https://antigravity.google/cli/install.ps1 | iex`.",
            cfg.providers.gemini_bin
        ));
    };

    let mut args = if is_agy { agy_args(false) } else { vec!["-p", ""] };
    if !model.is_empty() && model != "default" {
        args.push(if is_agy { "--model" } else { "-m" });
        args.push(model);
    }

    let sandbox_dir = std::env::temp_dir().join(format!("eq_gemini_arena_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&sandbox_dir).context("Falha ao criar sandbox temporário Arena Gemini")?;
    let _sandbox_guard = TempSandboxGuard(sandbox_dir.clone());
    let full_prompt = format!(
        "Responda de forma direta, técnica e rigorosa seguindo exatamente o formato pedido, sem preâmbulos.\n\n{prompt}"
    );
    let t0 = Instant::now();
    let mut cmd = build_os_command(&bin_path, &args);
    cmd.current_dir(&sandbox_dir);
    let input = if is_agy { agy_input(&full_prompt) } else { full_prompt.clone() };
    let (ok, stdout, stderr) = spawn_and_pipe_stdin(cmd, &input, 110).await?;
    let wall_ms = t0.elapsed().as_millis().max(1) as u64;
    if !ok && (is_agy || stdout.is_empty()) {
        return Err(anyhow!(
            "Antigravity/Gemini CLI falhou: {}",
            stderr.chars().take(240).collect::<String>()
        ));
    }

    let stdout = if is_agy { agy_response(&stdout)? } else { stdout };
    let input_tokens = (full_prompt.len() as u64 / 4).max(1);
    let output_tokens = (stdout.len() as u64 / 4).max(1);
    let is_flash = model.to_ascii_lowercase().contains("flash") || model.to_ascii_lowercase().contains("hydrogen");
    let (in_rate, out_rate) = if is_flash { (0.30, 2.50) } else { (1.25, 10.0) };
    let est_cost_usd =
        (input_tokens as f64 / 1_000_000.0) * in_rate + (output_tokens as f64 / 1_000_000.0) * out_rate;
    let tps = (output_tokens as f64 / (wall_ms as f64 / 1000.0).max(0.05)) as f32;

    Ok(CloudPromptResult {
        content: stdout,
        duration_ms: wall_ms,
        tokens_per_sec: tps,
        input_tokens,
        output_tokens,
        est_cost_usd,
        resolved_model: if model.is_empty() { None } else { Some(model.to_string()) },
    })
}

/// Runs a full autonomous coding/orchestration turn on Claude, Codex, AGY, or Gemini CLI inside `repo_path`.
/// Uses stdin piping (zero Windows quote escaping issues) and bounded timeout (20 minutes for deep autonomous work).
/// M32-01: Typed error marker for confirmed pre-execution launch failures (missing checkout dir,
/// missing binary, or OS `spawn()` error BEFORE child execution starts) so callers can cleanly
/// distinguish launch failure from runtime failure and restore retry eligibility.
#[derive(Debug)]
pub struct PreLaunchError(pub String);

impl std::fmt::Display for PreLaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PreLaunchError {}

pub struct LaunchedAutonomousProcess {
    agy_stream: bool,
    provider: String,
    child: tokio::process::Child,
    prompt: String,
    out_tmp: Option<std::path::PathBuf>,
    model_clean: String,
}

/// M32-01 + H31-01: Synchronously validates the checkout directory, resolves the CLI binary, and
/// spawns the OS child process BEFORE returning `Ok` — ensuring missing directories or spawn
/// errors NEVER report a false-positive "running" launch!
pub fn launch_autonomous_provider_process(
    cfg: &EquinoxConfig,
    provider: &str,
    model: Option<&str>,
    repo_path: &str,
    prompt: &str,
) -> Result<LaunchedAutonomousProcess> {
    let repo_dir = std::path::Path::new(repo_path);
    if repo_path.trim().is_empty() || !crate::config::validate_checkout_git_integrity(repo_dir) {
        return Err(anyhow::Error::new(PreLaunchError(format!(
            "Diretório de checkout ausente ou inválido (`{repo_path}`) — execução autônoma abortada."
        ))));
    }
    match provider {
        "claude" => {
            let bin = which_binary(&cfg.providers.claude_bin).ok_or_else(|| {
                anyhow::Error::new(PreLaunchError("Claude CLI não encontrado no PATH.".into()))
            })?;
            let mut args = vec!["-p", "--permission-mode", "acceptEdits", "--output-format", "json"];
            if let Some(m) = model.filter(|s| !s.trim().is_empty() && *s != "default") {
                args.push("--model");
                args.push(m);
            }
            let mut cmd = build_os_command(&bin, &args);
            cmd.current_dir(repo_dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            let child = cmd.spawn().map_err(|e| {
                anyhow::Error::new(PreLaunchError(format!("Falha ao iniciar CLI do Claude: {e}")))
            })?;
            Ok(LaunchedAutonomousProcess {
                provider: "claude".into(),
                agy_stream: false,
                child,
                prompt: prompt.to_string(),
                out_tmp: None,
                model_clean: String::new(),
            })
        }
        "codex" => {
            let bin = which_binary(&cfg.providers.codex_bin).ok_or_else(|| {
                anyhow::Error::new(PreLaunchError("Codex CLI não encontrado no PATH.".into()))
            })?;
            let out_tmp =
                std::env::temp_dir().join(format!("eq_codex_sess_{}.txt", Uuid::new_v4().simple()));
            let out_tmp_s = out_tmp.to_string_lossy().to_string();
            let mut args = vec![
                "exec",
                "-s",
                "workspace-write",
                "--skip-git-repo-check",
                "--json",
                "-o",
                &out_tmp_s,
                "-C",
                repo_path,
            ];
            let mut model_clean = String::new();
            let mut eff_cfg = String::new();
            if let Some(m) = model.filter(|s| !s.trim().is_empty() && *s != "default") {
                if let Some((mc, eff)) = m.rsplit_once(':') {
                    if matches!(eff, "low" | "medium" | "high" | "xhigh") {
                        model_clean = mc.to_string();
                        eff_cfg = format!("model_reasoning_effort={eff}");
                    } else {
                        model_clean = m.to_string();
                    }
                } else {
                    model_clean = m.to_string();
                }
            }
            if !model_clean.is_empty() {
                args.push("-m");
                args.push(&model_clean);
            }
            if !eff_cfg.is_empty() {
                args.push("-c");
                args.push(&eff_cfg);
            }
            args.push("-");
            let mut cmd = build_os_command(&bin, &args);
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            let child = cmd.spawn().map_err(|e| {
                anyhow::Error::new(PreLaunchError(format!("Falha ao iniciar CLI do Codex: {e}")))
            })?;
            Ok(LaunchedAutonomousProcess {
                provider: "codex".into(),
                agy_stream: false,
                child,
                prompt: prompt.to_string(),
                out_tmp: Some(out_tmp),
                model_clean,
            })
        }
        "gemini" => {
            let (bin, is_agy) = if let Some(p) = which_binary("agy") {
                (p, true)
            } else if let Some(p) = which_binary(&cfg.providers.gemini_bin) {
                (p, false)
            } else {
                return Err(anyhow::Error::new(PreLaunchError(
                    "CLI `agy`/`gemini` não encontrado no PATH.".into(),
                )));
            };
            let mut args = if is_agy {
                agy_args(true)
            } else {
                vec!["-p", ""]
            };
            if let Some(m) = model.filter(|s| !s.trim().is_empty() && *s != "default") {
                args.push(if is_agy { "--model" } else { "-m" });
                args.push(m);
            }
            let mut cmd = build_os_command(&bin, &args);
            cmd.current_dir(repo_dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            let child = cmd.spawn().map_err(|e| {
                anyhow::Error::new(PreLaunchError(format!(
                    "Falha ao iniciar CLI do AGY/Gemini: {e}"
                )))
            })?;
            Ok(LaunchedAutonomousProcess {
                provider: "gemini".into(),
                agy_stream: is_agy,
                child,
                prompt: if is_agy { agy_input(prompt) } else { prompt.to_string() },
                out_tmp: None,
                model_clean: String::new(),
            })
        }
        other => Err(anyhow::Error::new(PreLaunchError(format!(
            "Provedor `{other}` não suportado para sessão autônoma."
        )))),
    }
}

/// M33-04: Strict outcome classifier for autonomous CLI sessions.
/// Never records a nonzero exit, stdin delivery error, or explicit Claude `is_error=true` JSON
/// payload as `Ok`, while preserving stderr & partial stdout excerpts for diagnostics.
pub(crate) fn classify_autonomous_cli_outcome(
    provider: &str,
    ok: bool,
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
    file_msg: Option<&str>,
    model_clean: &str,
    stdin_err: Option<&str>,
) -> Result<(String, Option<String>)> {
    let exit_lbl = exit_code
        .map(|c| format!("exit={c}"))
        .unwrap_or_else(|| "exit=signal".into());
    let format_diag = |partial: &str| -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(se) = stdin_err.filter(|s| !s.trim().is_empty()) {
            parts.push(format!("stdin: {}", se.chars().take(160).collect::<String>()));
        }
        if !stderr.trim().is_empty() {
            parts.push(format!("stderr: {}", stderr.trim().chars().take(240).collect::<String>()));
        }
        if !partial.trim().is_empty() {
            parts.push(format!("partial_out: {}", partial.trim().chars().take(200).collect::<String>()));
        }
        if parts.is_empty() {
            exit_lbl.clone()
        } else {
            format!("{exit_lbl}; {}", parts.join(" | "))
        }
    };

    match provider {
        "claude" => {
            if let Some(se) = stdin_err.filter(|s| !s.trim().is_empty()) {
                return Err(anyhow!(
                    "Claude falhou ao receber prompt via stdin ({se}): {}",
                    format_diag(stdout)
                ));
            }
            // M35-05 + M36-06 + M37-04 + CL-L37-04: Single-pass strict structured envelope parse
            // extracting content & session_id from the SAME validated result envelope!
            match parse_claude_structured_envelope(stdout, 1000) {
                Ok((parsed, sid)) => {
                    if !ok {
                        return Err(anyhow!("Claude falhou ({})", format_diag(&parsed.content)));
                    }
                    Ok((parsed.content, sid))
                }
                Err(parse_err) => Err(anyhow!(
                    "Claude retornou saída estruturada inválida ({parse_err}; {})",
                    format_diag(stdout)
                )),
            }
        }
        "codex" => {
            if let Some(se) = stdin_err.filter(|s| !s.trim().is_empty()) {
                return Err(anyhow!(
                    "Codex falhou ao receber prompt via stdin ({se}): {}",
                    format_diag(stdout)
                ));
            }
            // M37-04 + M38-07: Share strict final-turn JSONL parser (`parse_codex_structured_jsonl`)
            // across autonomous & benchmark consumers — rejecting malformed lines, conflicting
            // `thread_id`s, explicit errors, and missing/unfinished final `turn.completed`!
            match parse_codex_structured_jsonl(stdout, file_msg) {
                Ok(parsed) => {
                    if !ok {
                        return Err(anyhow!("Codex falhou ({})", format_diag(&parsed.content)));
                    }
                    let _ = model_clean;
                    Ok((parsed.content, parsed.thread_id))
                }
                Err(parse_err) => Err(anyhow!(
                    "Codex retornou JSONL inválido ou incompleto ({parse_err}; {})",
                    format_diag(stdout)
                )),
            }
        }
        "gemini" => {
            if !ok || stdin_err.is_some() {
                return Err(anyhow!("AGY/Gemini falhou ({})", format_diag(stdout)));
            }
            Ok((stdout.to_string(), None))
        }
        other => Err(anyhow!(
            "Provedor `{other}` não suportado para sessão autônoma."
        )),
    }
}

/// Awaits completion of an already-launched autonomous provider CLI child process (1200s cap).
pub async fn finish_autonomous_provider_process(
    mut proc: LaunchedAutonomousProcess,
) -> Result<(String, Option<String>)> {
    let payload_bytes = proc.prompt.into_bytes();
    let timeout_secs = 1200u64;
    let out_res = tokio::time::timeout(Duration::from_secs(timeout_secs), async {
        let mut stdin_err: Option<String> = None;
        if let Some(mut stdin) = proc.child.stdin.take() {
            if let Err(e) = stdin.write_all(&payload_bytes).await {
                stdin_err = Some(e.to_string());
            } else if let Err(e) = stdin.shutdown().await {
                stdin_err = Some(e.to_string());
            }
        }
        let wait_res = proc.child.wait_with_output().await;
        (wait_res, stdin_err)
    })
    .await;
    let (output, stdin_err) = match out_res {
        Ok((Ok(out), se)) => (out, se),
        Ok((Err(e), _)) => {
            if let Some(p) = proc.out_tmp.as_ref() {
                let _ = std::fs::remove_file(p);
            }
            return Err(anyhow!("Falha aguardando saída do CLI do provedor: {e}"));
        }
        Err(_) => {
            if let Some(p) = proc.out_tmp.as_ref() {
                let _ = std::fs::remove_file(p);
            }
            return Err(anyhow!(
                "Timeout após {timeout_secs}s na chamada do provedor (processo encerrado)"
            ));
        }
    };

    let ok = output.status.success();
    let exit_code = output.status.code();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let file_msg = if proc.provider == "codex" {
        let content = proc
            .out_tmp
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok());
        if let Some(p) = proc.out_tmp.as_ref() {
            let _ = std::fs::remove_file(p);
        }
        content
    } else {
        None
    };

    if proc.agy_stream {
        if !ok || stdin_err.is_some() {
            return Err(anyhow!("Falha de transporte AGY (exit={exit_code:?}): {}", stderr.chars().take(240).collect::<String>()));
        }
        return Ok((agy_response(&stdout)?, None));
    }
    classify_autonomous_cli_outcome(
        &proc.provider,
        ok,
        exit_code,
        &stdout,
        &stderr,
        file_msg.as_deref(),
        &proc.model_clean,
        stdin_err.as_deref(),
    )
}

#[cfg(test)]
pub async fn run_autonomous_provider_session(
    cfg: &EquinoxConfig,
    provider: &str,
    model: Option<&str>,
    repo_path: &str,
    prompt: &str,
) -> Result<(String, Option<String>)> {
    let launched = launch_autonomous_provider_process(cfg, provider, model, repo_path, prompt)?;
    finish_autonomous_provider_process(launched).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cloud_targets_and_keeps_local_ollama_models_separate() {
        assert_eq!(parse_cloud_target("granite4:tiny-h"), None);
        assert_eq!(parse_cloud_target("qwen3.5:9b"), None);
        assert_eq!(
            parse_cloud_target("claude/sonnet"),
            Some(("claude".into(), "sonnet".into(), None))
        );
        assert_eq!(
            parse_cloud_target("codex/gpt-6.3-astra:high"),
            Some(("codex".into(), "gpt-6.3-astra".into(), Some("high".into())))
        );
        assert_eq!(
            parse_cloud_target("gemini/gemini-2.5-pro"),
            Some(("gemini".into(), "gemini-2.5-pro".into(), None))
        );
    }

    #[test]
    fn parses_claude_json_and_codex_jsonl_benchmark_outputs() {
        let claude_raw = r#"{"duration_api_ms":1127,"total_cost_usd":0.00013,"usage":{"input_tokens":2,"cache_creation_input_tokens":627,"output_tokens":18},"modelUsage":{"claude-haiku-5-5":{"canonicalModel":"claude-haiku-5-5"}},"is_error":false,"result":"OK"}"#;
        let c = parse_claude_json_output(claude_raw, 1449).unwrap();
        assert_eq!(c.content, "OK");
        assert_eq!(c.input_tokens, 629);
        assert_eq!(c.output_tokens, 18);
        assert_eq!(c.resolved_model.as_deref(), Some("claude-haiku-5-5"));
        assert!(c.est_cost_usd > 0.0);

        let codex_raw = "{\"type\":\"item.completed\",\"item\":{\"id\":\"item_0\",\"type\":\"agent_message\",\"text\":\"HELLO\"}}\n{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":5000,\"output_tokens\":40}}";
        let x = parse_codex_jsonl_output(codex_raw, None, "gpt-6.3-astra", 4000).unwrap();
        assert_eq!(x.content, "HELLO");
        assert_eq!(x.input_tokens, 5000);
        assert_eq!(x.output_tokens, 40);
        assert!(x.est_cost_usd > 0.0);

        // M38-07: Non-result Claude event carrying textual `result`, Codex missing `turn.completed`,
        // Codex completed turn followed by unfinished turn, mixed Codex `thread_id`s, and malformed
        // benchmark Codex JSONL MUST all be rejected!
        assert!(
            parse_claude_json_output(r#"{"type":"assistant","result":"not terminal"}"#, 100).is_err(),
            "Claude non-result event carrying textual `result` MUST be rejected!"
        );
        assert!(
            parse_claude_json_output(r#"{"type":123,"result":"bad type"}"#, 100).is_err(),
            "Claude non-string `type` carrying `result` MUST be rejected!"
        );
        assert!(
            parse_codex_jsonl_output(
                r#"{"type":"item.completed","item":{"type":"agent_message","text":"unclosed"}}"#,
                None,
                "gpt-6.3-astra",
                100,
            )
            .is_err(),
            "Codex agent_message without turn.completed MUST be rejected!"
        );
        assert!(
            parse_codex_jsonl_output(
                "{\"type\":\"turn.started\",\"thread_id\":\"t1\"}\n{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"ok\"}}\n{\"type\":\"turn.completed\"}\n{\"type\":\"turn.started\",\"thread_id\":\"t1\"}\n{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"partial\"}}",
                None,
                "gpt-6.3-astra",
                100,
            )
            .is_err(),
            "Codex completed turn followed by unfinished turn MUST be rejected!"
        );
        assert!(
            parse_codex_jsonl_output(
                "{\"type\":\"thread.started\",\"thread_id\":\"t1\"}\n{\"type\":\"item.completed\",\"thread_id\":\"t2\",\"item\":{\"type\":\"agent_message\",\"text\":\"ok\"}}\n{\"type\":\"turn.completed\",\"thread_id\":\"t2\"}",
                None,
                "gpt-6.3-astra",
                100,
            )
            .is_err(),
            "Codex mixed thread_id across stream MUST be rejected!"
        );
        assert!(
            parse_codex_jsonl_output(
                "{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"ok\"}}\n{truncated\n{\"type\":\"turn.completed\"}",
                None,
                "gpt-6.3-astra",
                100,
            )
            .is_err(),
            "Benchmark Codex malformed JSONL MUST be rejected!"
        );
        // M39-08 + CL-L39-04: Reject multi-object untyped Claude envelopes, Codex reusing prior
        // turn's answer when final turn has no message, and empty silent Codex `turn.completed`!
        assert!(
            parse_claude_json_output(
                "{\"type\":\"system\",\"msg\":\"init\"}\n{\"result\":\"untyped in stream\"}",
                100,
            )
            .is_err(),
            "M39-08: Multi-object Claude stream MUST require explicit `type == \"result\"`!"
        );
        // L40-02: Array-wrapped or scalar-prefixed untyped legacy objects MUST NOT pass!
        assert!(
            parse_claude_json_output(r#"[{"result":"legacy"}]"#, 100).is_err(),
            "L40-02: Array-wrapped legacy envelope MUST be rejected!"
        );
        assert!(
            parse_claude_json_output("\"ok\"\n{\"result\":\"legacy\"}", 100).is_err(),
            "L40-02: Scalar-prefixed untyped object MUST be rejected!"
        );
        assert_eq!(
            parse_claude_json_output(r#"{"result":"standalone ok"}"#, 100)
                .unwrap()
                .content,
            "standalone ok"
        );
        assert!(
            parse_codex_jsonl_output(
                "{\"type\":\"turn.started\"}\n{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"Turn1\"}}\n{\"type\":\"turn.completed\"}\n{\"type\":\"turn.started\"}\n{\"type\":\"turn.completed\"}",
                None,
                "gpt-6.3-astra",
                100,
            )
            .is_err(),
            "M39-08: Codex second completed turn without message MUST NOT return stale Turn1 output!"
        );
        assert!(
            parse_codex_jsonl_output(
                "{\"type\":\"turn.completed\"}",
                None,
                "gpt-6.3-astra",
                100,
            )
            .is_err(),
            "M39-08: Standalone empty Codex `turn.completed` without content MUST be rejected!"
        );
    }

    #[test]
    fn subscription_cli_args_pipe_prompt_via_stdin_without_cmd_length_limit() {
        let codex_args = build_subscription_cli_args("codex", false, None).unwrap();
        assert!(codex_args.contains(&"exec".to_string()));
        assert!(codex_args.contains(&"workspace-write".to_string()));
        assert_eq!(codex_args.last().map(String::as_str), Some("-"));

        let claude_args = build_subscription_cli_args("claude", false, None).unwrap();
        assert!(claude_args.contains(&"-p".to_string()));
        assert!(claude_args.contains(&"acceptEdits".to_string()));

        let agy_args = build_subscription_cli_args("gemini", true, None).unwrap();
        assert!(agy_args.contains(&"--mode".to_string()));
        assert!(agy_args.contains(&"accept-edits".to_string()));
        assert!(!agy_args.contains(&"-p".to_string()));
        assert_eq!(&agy_args[..4], &["--input-format", "stream-json", "--output-format", "stream-json"]);
        assert_eq!(build_subscription_cli_args("gemini", false, None).unwrap(), ["-p", ""]);
    }

    #[test]
    fn agy_single_turn_preserves_stdin_and_only_accepts_one_complete_result() {
        let prompt = format!("Olá \"dev\"\n{}", "x".repeat(10_000));
        let payload = agy_input(&prompt);
        assert!(payload.ends_with('\n'));
        assert_eq!(payload.lines().count(), 1);
        let event: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(event["event"], "user");
        assert_eq!(event["message"]["content"], prompt);
        let valid = r#"{"event":"result","result":{"status":"SUCCESS","response":"teste"}} "#;
        let init = r#"{"event":"init"}"#;
        assert_eq!(agy_response(&format!("{init}\r\n{valid}\n")).unwrap(), "teste");
        for bad in [init, "", "not json", r#"{"event":"result","result":{"status":"ERROR","response":"parcial"}}"#,
                    r#"{"event":"result","result":{"status":"SUCCESS","response":" "}}"#] {
            assert!(agy_response(bad).is_err());
        }
        assert!(agy_response(&format!("{valid}\n{valid}")).is_err());
    }

    #[test]
    fn readonly_review_cli_enforces_strict_isolation_and_fails_closed_for_gemini() {
        let claude = build_readonly_review_cli_args("claude", false, "/tmp/sandbox", Some("/tmp/empty.json")).unwrap();
        assert!(claude.contains(&"--safe-mode".to_string()));
        assert!(claude.contains(&"--setting-sources".to_string()));
        assert!(!claude.contains(&"--bare".to_string()));
        assert!(claude.contains(&"--strict-mcp-config".to_string()));
        assert!(claude.contains(&"plan".to_string()));
        assert!(claude.contains(&"--no-session-persistence".to_string()));
        assert!(!claude.contains(&"bypassPermissions".to_string()));
        let tools_idx = claude.iter().position(|a| a == "--tools").unwrap();
        assert_eq!(claude[tools_idx + 1], "");

        let codex = build_readonly_review_cli_args("codex", false, "/tmp/sandbox", None).unwrap();
        assert!(codex.contains(&"read-only".to_string()));
        assert!(codex.contains(&"--ephemeral".to_string()));
        assert!(codex.contains(&"--ignore-user-config".to_string()));
        assert!(codex.contains(&"/tmp/sandbox".to_string()));

        // Gemini must FAIL CLOSED until verified tool-disabled + no-MCP isolation exists
        assert!(build_readonly_review_cli_args("gemini", false, "/tmp/sandbox", None).is_err());
        assert!(build_readonly_review_cli_args("gemini", true, "/tmp/sandbox", None).is_err());
    }

    #[test]
    fn h21_01_subscription_cli_preserves_whitespace_cwd_verbatim() {
        let base = std::env::temp_dir().join(format!("eqx_h21_cwd_{}", uuid::Uuid::new_v4().simple()));
        let plain_dir = base.join("repo");
        #[cfg(unix)]
        let spaced_dir = base.join("repo ");
        #[cfg(windows)]
        let spaced_dir = base.join(" repo");
        std::fs::create_dir_all(&plain_dir).unwrap();
        std::fs::create_dir_all(&spaced_dir).unwrap();

        let spaced_str = spaced_dir.to_string_lossy().to_string();
        let args = build_subscription_cli_args("codex", false, Some(&spaced_str)).unwrap();
        let c_idx = args.iter().position(|a| a == "-C").expect("codex -C arg");
        assert_eq!(
            args[c_idx + 1],
            spaced_str,
            "Provider CLI args MUST preserve whitespace-bearing directory verbatim!"
        );
        assert_ne!(args[c_idx + 1], plain_dir.to_string_lossy().to_string());

        // L22-03 + M23-03: Execute `run_subscription_cli` end-to-end against a mock CLI binary and
        // observe the spawned child process's ACTUAL OS working directory inside explicit non-whitespace
        // delimiters (`[CWD:...]`) so outer stdout `.trim()` NEVER strips Unix trailing spaces!
        #[cfg(windows)]
        let mock_bin = {
            let p = base.join("mock_cwd_provider.cmd");
            std::fs::write(&p, "@echo off\r\necho [CWD:%CD%]\r\n").unwrap();
            p
        };
        #[cfg(unix)]
        let mock_bin = {
            use std::os::unix::fs::PermissionsExt;
            let p = base.join("mock_cwd_provider.sh");
            std::fs::write(&p, "#!/bin/sh\nprintf '[CWD:%s]\\n' \"$(pwd -P)\"\n").unwrap();
            let mut perms = std::fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&p, perms).unwrap();
            p
        };

        let mut cfg = EquinoxConfig::default();
        cfg.providers.claude_bin = mock_bin.to_string_lossy().to_string();
        cfg.providers.codex_bin = mock_bin.to_string_lossy().to_string();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let canon_spaced = std::fs::canonicalize(&spaced_dir).unwrap();
        let canon_plain = std::fs::canonicalize(&plain_dir).unwrap();

        for prov in ["claude", "codex"] {
            let out = rt
                .block_on(run_subscription_cli(&cfg, prov, "verify cwd", Some(&spaced_str)))
                .unwrap_or_else(|e| panic!("mock {prov} run failed: {e}"));
            let start = out
                .find("[CWD:")
                .unwrap_or_else(|| panic!("mock {prov} must emit [CWD:...] marker, got: {out:?}"))
                + 5;
            let tail = &out[start..];
            let end = tail
                .find(']')
                .unwrap_or_else(|| panic!("mock {prov} missing closing `]` delimiter, got: {out:?}"));
            // Extract inner path verbatim WITHOUT trimming leading/trailing spaces!
            let observed_raw = &tail[..end];
            let observed_canon = std::fs::canonicalize(observed_raw)
                .unwrap_or_else(|e| panic!("failed to canonicalize observed cwd `{observed_raw:?}`: {e}"));
            assert_eq!(
                observed_canon, canon_spaced,
                "Spawned `{prov}` process MUST execute in verbatim whitespace-bearing dir!"
            );
            assert_ne!(
                observed_canon, canon_plain,
                "Spawned `{prov}` process MUST NOT trim into sibling `repo` dir!"
            );
        }

        let _ = std::fs::remove_dir_all(&base);
    }
}
