use crate::brain;
use crate::config::{EquinoxConfig, which_binary};
use crate::db::Db;
use crate::llm::LocalEngineManager;
use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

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
        let path = which_binary(&bin_name);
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

pub async fn run_subscription_cli(
    cfg: &EquinoxConfig,
    provider: &str,
    prompt: &str,
    cwd: Option<&str>,
) -> Result<String> {
    let (bin_name, args): (&str, Vec<&str>) = match provider {
        "claude" => (&cfg.providers.claude_bin, vec!["-p", prompt, "--output-format", "text"]),
        "codex" => (&cfg.providers.codex_bin, vec!["exec", prompt]),
        "gemini" => (&cfg.providers.gemini_bin, vec!["-p", prompt]),
        other => return Err(anyhow!("Unsupported subscription CLI provider: {other}")),
    };

    let bin_path = which_binary(bin_name).ok_or_else(|| {
        anyhow!("Provider CLI `{bin_name}` not found on PATH. Install it or update ~/.equinox/config.toml.")
    })?;

    let mut cmd = build_os_command(&bin_path, &args);
    if let Some(dir) = cwd.filter(|d| !d.trim().is_empty()) {
        cmd.current_dir(dir);
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let output = tokio::time::timeout(Duration::from_secs(300), cmd.output())
        .await
        .map_err(|_| anyhow!("Provider `{provider}` timed out after 300s"))?
        .with_context(|| format!("Failed spawning `{provider}` CLI"))?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

    if !output.status.success() {
        return Err(anyhow!(
            "Provider `{provider}` exited with {:?}: {}",
            output.status.code(),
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
            .chat(&cfg.local_engine, &messages, None, 0.2, 2048)
            .await?;
        let local_tok = resp.prompt_tokens + resp.completion_tokens;
        let saved_tok = local_tok + 2500;
        let _ = db.log_event(
            "handoff",
            "local",
            &format!("Peer ask: {caller_provider} -> local"),
            &prompt.chars().take(180).collect::<String>(),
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

fn build_os_command(bin: &PathBuf, args: &[&str]) -> Command {
    let ext = bin
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    if cfg!(windows) && ext == "ps1" {
        let mut c = Command::new("powershell");
        c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"]);
        c.arg(bin);
        c.args(args);
        c
    } else if cfg!(windows) && (ext == "cmd" || ext == "bat") {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(bin);
        c.args(args);
        c
    } else {
        let mut c = Command::new(bin);
        c.args(args);
        c
    }
}
