use crate::config::EquinoxConfig;
use crate::db::{Db, McpGatewayServer, McpGatewayTool};
use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::broadcast;

const EST_TOKENS_PER_MCP_SERVER: i64 = 950;
const GATEWAY_META_OVERHEAD_TOKENS: i64 = 950;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderGatewaySummary {
    pub provider: String,
    pub label: String,
    pub config_path: String,
    pub eager_count: usize,
    pub absorbed_count: usize,
    pub eager_tokens_est: i64,
    pub saved_tokens_est: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayOverview {
    pub total_servers: usize,
    pub absorbed_servers: usize,
    pub indexed_tools: usize,
    pub current_eager_turn0_tokens: i64,
    pub gateway_meta_tokens: i64,
    pub saved_turn0_tokens: i64,
    pub potential_additional_savings: i64,
    pub providers: Vec<ProviderGatewaySummary>,
    pub servers: Vec<McpGatewayServer>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AbsorbResult {
    pub provider: String,
    pub absorbed_names: Vec<String>,
    pub backup_path: String,
    pub est_turn0_tokens_freed: i64,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreResult {
    pub provider: String,
    pub restored_names: Vec<String>,
    pub message: String,
}

fn provider_config_paths(provider: &str) -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return vec![];
    };
    match provider {
        "claude" => vec![home.join(".claude.json"), home.join(".claude").join("settings.json")],
        "codex" => vec![home.join(".codex").join("config.toml")],
        "gemini" => vec![home.join(".gemini").join("antigravity").join("mcp_config.json")],
        _ => vec![],
    }
}

fn make_server_id(provider: &str, name: &str) -> String {
    format!("{}:{}", provider.to_ascii_lowercase(), name.trim().to_ascii_lowercase())
}

/// Scans Claude, Codex, and Antigravity configs for configured MCP servers and syncs metadata into SQLite
/// WITHOUT modifying any user config files.
pub fn scan_provider_mcps(db: &Db) -> Result<GatewayOverview> {
    let existing: HashMap<String, McpGatewayServer> = db
        .list_mcp_gateway_servers()?
        .into_iter()
        .map(|s| (s.id.clone(), s))
        .collect();

    let mut providers_summary = Vec::new();
    let now = Utc::now().to_rfc3339();

    for (pid, label) in [
        ("claude", "Claude Code"),
        ("codex", "Codex CLI"),
        ("gemini", "Antigravity / Gemini"),
    ] {
        let paths = provider_config_paths(pid);
        let mut discovered: Vec<McpGatewayServer> = Vec::new();
        let mut primary_path = paths
            .first()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();

        for p in &paths {
            if !p.is_file() {
                continue;
            }
            if discovered.is_empty() {
                primary_path = p.to_string_lossy().replace('\\', "/");
            }
            if pid == "codex" {
                discovered.extend(parse_codex_toml_mcps(p, &existing, &now));
            } else {
                discovered.extend(parse_json_mcps(pid, p, &existing, &now));
            }
        }

        // Deduplicate discovered by server id
        let mut seen = std::collections::HashSet::new();
        let mut eager_count = 0usize;
        for mut srv in discovered {
            if !seen.insert(srv.id.clone()) {
                continue;
            }
            eager_count += 1;
            // Currently present in provider's config file -> eager (not absorbed)
            srv.absorbed = false;
            srv.est_tokens_saved = 0;
            let _ = db.upsert_mcp_gateway_server(&srv);
        }

        let all_for_provider: Vec<McpGatewayServer> = db
            .list_mcp_gateway_servers()?
            .into_iter()
            .filter(|s| s.source_provider == pid)
            .collect();
        let absorbed_count = all_for_provider.iter().filter(|s| s.absorbed).count();

        providers_summary.push(ProviderGatewaySummary {
            provider: pid.into(),
            label: label.into(),
            config_path: primary_path,
            eager_count,
            absorbed_count,
            eager_tokens_est: eager_count as i64 * EST_TOKENS_PER_MCP_SERVER,
            saved_tokens_est: absorbed_count as i64 * EST_TOKENS_PER_MCP_SERVER,
        });
    }

    build_overview(db, providers_summary)
}

pub fn get_gateway_overview(db: &Db) -> Result<GatewayOverview> {
    scan_provider_mcps(db)
}

fn build_overview(db: &Db, providers: Vec<ProviderGatewaySummary>) -> Result<GatewayOverview> {
    let servers = db.list_mcp_gateway_servers()?;
    let absorbed_servers = servers.iter().filter(|s| s.absorbed).count();
    let indexed_tools: usize = db
        .search_mcp_gateway_tools("", None, 500)
        .map(|v| v.len())
        .unwrap_or(0);
    let current_eager_turn0_tokens: i64 = providers.iter().map(|p| p.eager_tokens_est).sum();
    let saved_turn0_tokens: i64 = providers.iter().map(|p| p.saved_tokens_est).sum();
    let potential_additional_savings =
        current_eager_turn0_tokens.saturating_sub(GATEWAY_META_OVERHEAD_TOKENS);

    Ok(GatewayOverview {
        total_servers: servers.len(),
        absorbed_servers,
        indexed_tools,
        current_eager_turn0_tokens,
        gateway_meta_tokens: GATEWAY_META_OVERHEAD_TOKENS,
        saved_turn0_tokens,
        potential_additional_savings,
        providers,
        servers,
    })
}

fn parse_json_mcps(
    provider: &str,
    path: &Path,
    existing: &HashMap<String, McpGatewayServer>,
    now: &str,
) -> Vec<McpGatewayServer> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return vec![];
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return vec![];
    };
    let Some(map) = val.get("mcpServers").and_then(|v| v.as_object()) else {
        return vec![];
    };
    let mut out = Vec::new();
    for (name, cfg) in map {
        if name.eq_ignore_ascii_case("equinox") {
            continue;
        }
        let id = make_server_id(provider, name);
        let prev = existing.get(&id);
        let url = cfg
            .get("url")
            .or_else(|| cfg.get("serverUrl"))
            .and_then(|v| v.as_str())
            .map(String::from);
        let command = cfg.get("command").and_then(|v| v.as_str()).map(String::from);
        let args = cfg
            .get("args")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
            .unwrap_or_default();
        let env_json = cfg
            .get("env")
            .map(|v| v.to_string())
            .unwrap_or_else(|| "{}".to_string());
        let headers_json = cfg
            .get("headers")
            .map(|v| v.to_string())
            .unwrap_or_else(|| "{}".to_string());
        let transport = if url.is_some() { "http" } else { "stdio" }.to_string();

        out.push(McpGatewayServer {
            id,
            name: name.clone(),
            source_provider: provider.to_string(),
            transport,
            command,
            args,
            env_json,
            url,
            headers_json,
            enabled: prev.map(|p| p.enabled).unwrap_or(true),
            absorbed: false,
            tool_count: prev.map(|p| p.tool_count).unwrap_or(0),
            est_tokens_saved: 0,
            last_indexed_at: prev.and_then(|p| p.last_indexed_at.clone()),
            created_at: prev.map(|p| p.created_at.clone()).unwrap_or_else(|| now.to_string()),
        });
    }
    out
}

fn parse_codex_toml_mcps(
    path: &Path,
    existing: &HashMap<String, McpGatewayServer>,
    now: &str,
) -> Vec<McpGatewayServer> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return vec![];
    };
    let Ok(doc) = raw.parse::<toml::Table>() else {
        return vec![];
    };
    let Some(map) = doc.get("mcp_servers").and_then(|v| v.as_table()) else {
        return vec![];
    };
    let mut out = Vec::new();
    for (name, val) in map {
        if name.eq_ignore_ascii_case("equinox") {
            continue;
        }
        let Some(tbl) = val.as_table() else {
            continue;
        };
        let id = make_server_id("codex", name);
        let prev = existing.get(&id);
        let url = tbl.get("url").and_then(|v| v.as_str()).map(String::from);
        let command = tbl.get("command").and_then(|v| v.as_str()).map(String::from);
        let args = tbl
            .get("args")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
            .unwrap_or_default();
        let env_json = tbl
            .get("env")
            .and_then(|v| serde_json::to_string(v).ok())
            .unwrap_or_else(|| "{}".to_string());
        let headers_json = tbl
            .get("http_headers")
            .or_else(|| tbl.get("headers"))
            .and_then(|v| serde_json::to_string(v).ok())
            .unwrap_or_else(|| "{}".to_string());
        let transport = if url.is_some() { "http" } else { "stdio" }.to_string();

        out.push(McpGatewayServer {
            id,
            name: name.clone(),
            source_provider: "codex".to_string(),
            transport,
            command,
            args,
            env_json,
            url,
            headers_json,
            enabled: prev.map(|p| p.enabled).unwrap_or(true),
            absorbed: false,
            tool_count: prev.map(|p| p.tool_count).unwrap_or(0),
            est_tokens_saved: 0,
            last_indexed_at: prev.and_then(|p| p.last_indexed_at.clone()),
            created_at: prev.map(|p| p.created_at.clone()).unwrap_or_else(|| now.to_string()),
        });
    }
    out
}

/// Safely absorbs eager MCP servers from a provider config into Equinox's Meta-MCP Gateway.
/// ALWAYS saves a timestamped backup in `~/.equinox/gateway_backups/` before modifying any file.
pub fn absorb_provider_mcps(
    db: &Db,
    tx: &broadcast::Sender<String>,
    provider: &str,
    selected_names: Option<Vec<String>>,
) -> Result<AbsorbResult> {
    let pid = provider.trim().to_ascii_lowercase();
    if !matches!(pid.as_str(), "claude" | "codex" | "gemini") {
        return Err(anyhow!("Provedor inválido para Meta-MCP Gateway: {provider}"));
    }
    // Ensure catalog is fresh before removing entries
    let _ = scan_provider_mcps(db)?;

    let paths = provider_config_paths(&pid);
    let target_path = paths
        .iter()
        .find(|p| p.is_file())
        .cloned()
        .ok_or_else(|| anyhow!("Arquivo de configuração de `{pid}` não encontrado."))?;

    let backup_path = backup_config_file(&pid, &target_path)?;
    let filter_set: Option<std::collections::HashSet<String>> = selected_names.map(|v| {
        v.into_iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .collect()
    });

    let absorbed_names = if pid == "codex" {
        absorb_codex_toml(&target_path, filter_set.as_ref())?
    } else {
        absorb_json_config(&target_path, filter_set.as_ref())?
    };

    let servers = db.list_mcp_gateway_servers()?;
    for mut s in servers {
        if s.source_provider == pid
            && absorbed_names
                .iter()
                .any(|n| n.eq_ignore_ascii_case(&s.name))
        {
            s.absorbed = true;
            s.est_tokens_saved = EST_TOKENS_PER_MCP_SERVER;
            db.upsert_mcp_gateway_server(&s)?;
            // Seed a lightweight placeholder tool catalog entry if not yet indexed so search works immediately
            if s.tool_count == 0 {
                let placeholder = McpGatewayTool {
                    server_id: s.id.clone(),
                    server_name: s.name.clone(),
                    tool_name: "default".into(),
                    description: format!(
                        "Backend MCP `{}` ({}) — indexe ferramentas ou chame sob demanda via Equinox Meta-MCP Gateway.",
                        s.name, s.transport
                    ),
                    input_schema_json: json!({"type": "object", "properties": {}}).to_string(),
                    updated_at: Utc::now().to_rfc3339(),
                };
                let _ = db.replace_mcp_gateway_tools(&s.id, &[placeholder]);
            }
        }
    }

    let freed = absorbed_names.len() as i64 * EST_TOKENS_PER_MCP_SERVER;
    let msg = format!(
        "{} servidores MCP de `{pid}` absorvidos no Meta-MCP Gateway (~{}k tokens/turno liberados no Turno 0! Backup salvo).",
        absorbed_names.len(),
        freed / 1000
    );
    let _ = db.log_event("mcp_gateway", &pid, "Meta-MCP absorveu servidores", &msg, 0, freed);
    let _ = tx.send(json!({"type": "gateway_updated", "data": {"provider": pid, "absorbed": absorbed_names.len()}}).to_string());

    Ok(AbsorbResult {
        provider: pid,
        absorbed_names,
        backup_path,
        est_turn0_tokens_freed: freed,
        message: msg,
    })
}

/// Restores all absorbed MCP servers for `provider` back into its native config file (1-click rollback).
pub fn restore_provider_mcps(
    db: &Db,
    tx: &broadcast::Sender<String>,
    provider: &str,
) -> Result<RestoreResult> {
    let pid = provider.trim().to_ascii_lowercase();
    let paths = provider_config_paths(&pid);
    let target_path = paths
        .iter()
        .find(|p| p.is_file())
        .cloned()
        .ok_or_else(|| anyhow!("Arquivo de configuração de `{pid}` não encontrado."))?;

    let absorbed: Vec<McpGatewayServer> = db
        .list_mcp_gateway_servers()?
        .into_iter()
        .filter(|s| s.source_provider == pid && s.absorbed)
        .collect();
    if absorbed.is_empty() {
        return Ok(RestoreResult {
            provider: pid,
            restored_names: vec![],
            message: "Nenhum servidor absorvido para restaurar.".into(),
        });
    }

    let _ = backup_config_file(&pid, &target_path)?;
    if pid == "codex" {
        restore_codex_toml(&target_path, &absorbed)?;
    } else {
        restore_json_config(&target_path, &absorbed)?;
    }

    let mut restored_names = Vec::new();
    for mut s in absorbed {
        restored_names.push(s.name.clone());
        s.absorbed = false;
        s.est_tokens_saved = 0;
        db.upsert_mcp_gateway_server(&s)?;
    }

    let msg = format!(
        "{} servidores MCP restaurados na config nativa de `{pid}`.",
        restored_names.len()
    );
    let _ = db.log_event("mcp_gateway", &pid, "Meta-MCP restaurou servidores", &msg, 0, 0);
    let _ = tx.send(json!({"type": "gateway_updated", "data": {"provider": pid, "restored": restored_names.len()}}).to_string());

    Ok(RestoreResult {
        provider: pid,
        restored_names,
        message: msg,
    })
}

fn backup_config_file(provider: &str, path: &Path) -> Result<String> {
    let dir = EquinoxConfig::home_dir().join("gateway_backups");
    std::fs::create_dir_all(&dir)?;
    let ts = Utc::now().format("%Y%m%d_%H%M%S");
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config");
    let dst = dir.join(format!("{provider}_{ts}_{fname}.bak"));
    std::fs::copy(path, &dst)?;
    Ok(dst.to_string_lossy().replace('\\', "/"))
}

fn absorb_codex_toml(
    path: &Path,
    filter: Option<&std::collections::HashSet<String>>,
) -> Result<Vec<String>> {
    let raw = std::fs::read_to_string(path)?;
    let mut doc: toml::Table = raw.parse().context("Falha ao ler TOML do Codex")?;
    let mut removed = Vec::new();
    if let Some(tbl) = doc.get_mut("mcp_servers").and_then(|i| i.as_table_mut()) {
        let keys: Vec<String> = tbl
            .keys()
            .cloned()
            .filter(|k| !k.eq_ignore_ascii_case("equinox"))
            .filter(|k| {
                filter
                    .map(|f| f.contains(&k.to_ascii_lowercase()))
                    .unwrap_or(true)
            })
            .collect();
        for k in keys {
            tbl.remove(&k);
            removed.push(k);
        }
    }
    std::fs::write(path, toml::to_string_pretty(&doc)?)?;
    Ok(removed)
}

fn restore_codex_toml(path: &Path, servers: &[McpGatewayServer]) -> Result<()> {
    let raw = std::fs::read_to_string(path)?;
    let mut doc: toml::Table = raw.parse().context("Falha ao ler TOML do Codex")?;
    let entry = doc
        .entry("mcp_servers".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let tbl = entry
        .as_table_mut()
        .ok_or_else(|| anyhow!("mcp_servers não é tabela TOML"))?;
    for s in servers {
        let mut st = toml::Table::new();
        if let Some(ref url) = s.url {
            st.insert("url".into(), toml::Value::String(url.clone()));
        } else if let Some(ref cmd) = s.command {
            st.insert("command".into(), toml::Value::String(cmd.clone()));
            let arr: Vec<toml::Value> = s
                .args
                .iter()
                .map(|a| toml::Value::String(a.clone()))
                .collect();
            st.insert("args".into(), toml::Value::Array(arr));
        }
        tbl.insert(s.name.clone(), toml::Value::Table(st));
    }
    std::fs::write(path, toml::to_string_pretty(&doc)?)?;
    Ok(())
}

fn absorb_json_config(
    path: &Path,
    filter: Option<&std::collections::HashSet<String>>,
) -> Result<Vec<String>> {
    let raw = std::fs::read_to_string(path)?;
    let mut val: Value = serde_json::from_str(&raw)?;
    let mut removed = Vec::new();
    if let Some(map) = val.get_mut("mcpServers").and_then(|v| v.as_object_mut()) {
        let keys: Vec<String> = map
            .keys()
            .cloned()
            .filter(|k| !k.eq_ignore_ascii_case("equinox"))
            .filter(|k| {
                filter
                    .map(|f| f.contains(&k.to_ascii_lowercase()))
                    .unwrap_or(true)
            })
            .collect();
        for k in keys {
            map.remove(&k);
            removed.push(k);
        }
    }
    std::fs::write(path, serde_json::to_string_pretty(&val)?)?;
    Ok(removed)
}

fn restore_json_config(path: &Path, servers: &[McpGatewayServer]) -> Result<()> {
    let raw = std::fs::read_to_string(path)?;
    let mut val: Value = serde_json::from_str(&raw)?;
    if val.get("mcpServers").is_none() {
        val["mcpServers"] = json!({});
    }
    let map = val["mcpServers"]
        .as_object_mut()
        .ok_or_else(|| anyhow!("mcpServers inválido"))?;
    for s in servers {
        let mut obj = serde_json::Map::new();
        if let Some(ref url) = s.url {
            obj.insert("url".into(), json!(url));
        } else if let Some(ref cmd) = s.command {
            obj.insert("command".into(), json!(cmd));
            obj.insert("args".into(), json!(s.args));
        }
        if let Ok(env_v) = serde_json::from_str::<Value>(&s.env_json) {
            if env_v.as_object().map(|m| !m.is_empty()).unwrap_or(false) {
                obj.insert("env".into(), env_v);
            }
        }
        map.insert(s.name.clone(), Value::Object(obj));
    }
    std::fs::write(path, serde_json::to_string_pretty(&val)?)?;
    Ok(())
}

/// Live-indexes a backend MCP server's tool catalog (`tools/list`) with an 8-second timeout.
pub async fn index_gateway_server(db: &Db, server_id: &str) -> Result<usize> {
    let mut srv = db
        .list_mcp_gateway_servers()?
        .into_iter()
        .find(|s| s.id == server_id || s.name.eq_ignore_ascii_case(server_id))
        .ok_or_else(|| anyhow!("Servidor MCP `{server_id}` não encontrado no Gateway."))?;

    let tools_val = if srv.transport == "http" {
        let url = srv
            .url
            .as_deref()
            .ok_or_else(|| anyhow!("URL ausente para servidor HTTP `{}`", srv.name))?;
        fetch_http_tools_list(url, &srv.headers_json).await?
    } else {
        fetch_stdio_tools_list(&srv).await?
    };

    let now = Utc::now().to_rfc3339();
    let mut tools = Vec::new();
    for t in tools_val {
        let Some(tname) = t.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let desc = t
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .chars()
            .take(360)
            .collect();
        let schema = t
            .get("inputSchema")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
        tools.push(McpGatewayTool {
            server_id: srv.id.clone(),
            server_name: srv.name.clone(),
            tool_name: tname.to_string(),
            description: desc,
            input_schema_json: schema.to_string(),
            updated_at: now.clone(),
        });
    }

    let count = tools.len();
    db.replace_mcp_gateway_tools(&srv.id, &tools)?;
    srv.tool_count = count as i64;
    srv.last_indexed_at = Some(now);
    db.upsert_mcp_gateway_server(&srv)?;
    Ok(count)
}

/// Calls a tool on any registered backend MCP server on-demand (lazy execution).
pub async fn call_gateway_tool(
    db: &Db,
    server_name: &str,
    tool_name: &str,
    arguments: Value,
) -> Result<Value> {
    let srv = db
        .list_mcp_gateway_servers()?
        .into_iter()
        .find(|s| s.name.eq_ignore_ascii_case(server_name) || s.id.eq_ignore_ascii_case(server_name))
        .ok_or_else(|| anyhow!("Servidor MCP `{server_name}` não registrado no Equinox Gateway."))?;

    let res = if srv.transport == "http" {
        let url = srv
            .url
            .as_deref()
            .ok_or_else(|| anyhow!("URL ausente para `{server_name}`"))?;
        call_http_mcp_tool(url, &srv.headers_json, tool_name, arguments).await?
    } else {
        call_stdio_mcp_tool(&srv, tool_name, arguments).await?
    };

    let serialized = serde_json::to_string_pretty(&res).unwrap_or_default();
    const CONTEXT_MODE_THRESHOLD_CHARS: usize = 5_500;
    let final_res = if serialized.len() > CONTEXT_MODE_THRESHOLD_CHARS {
        let label = format!("{}.{}", srv.name, tool_name);
        if let Ok((blob_id, chunks, raw_chars)) = db.stash_context_blob(&label, &serialized) {
            let preview: String = serialized.chars().take(1_100).collect();
            let tokens_saved = ((raw_chars - 1_100).max(0) / 4) + EST_TOKENS_PER_MCP_SERVER;
            let _ = db.log_event(
                "context_mode",
                &srv.source_provider,
                &format!("Context-Mode sandboxing: {label}"),
                &format!("{} chars -> 1.1k preview ({chunks} chunks FTS5 em {blob_id})", raw_chars),
                0,
                tokens_saved,
            );
            json!({
                "context_mode": true,
                "blob_id": blob_id,
                "label": label,
                "raw_chars": raw_chars,
                "chunks": chunks,
                "est_tokens_saved": tokens_saved,
                "how_to_read": format!("Output grande armazenado em SQLite FTS5 local para economizar 95%+ de contexto. Chame equinox_search_output(blob_id=\"{blob_id}\", query=\"<palavras-chave>\") para ler apenas os trechos relevantes."),
                "preview": preview
            })
        } else {
            res
        }
    } else {
        let _ = db.log_event(
            "mcp_gateway",
            &srv.source_provider,
            &format!("Lazy MCP call: {}.{}", srv.name, tool_name),
            "Executado sob demanda sem carregar schemas globais no Turno 0",
            0,
            EST_TOKENS_PER_MCP_SERVER,
        );
        res
    };

    Ok(final_res)
}

async fn fetch_http_tools_list(url: &str, headers_json: &str) -> Result<Vec<Value>> {
    let client = Client::builder().timeout(Duration::from_secs(8)).build()?;
    let mut req = client.post(url).json(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list",
        "params": {}
    }));
    if let Ok(hdrs) = serde_json::from_str::<HashMap<String, String>>(headers_json) {
        for (k, v) in hdrs {
            req = req.header(k, v);
        }
    }
    let resp = req.send().await?;
    let body: Value = resp.json().await?;
    Ok(body
        .pointer("/result/tools")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default())
}

async fn call_http_mcp_tool(
    url: &str,
    headers_json: &str,
    tool_name: &str,
    arguments: Value,
) -> Result<Value> {
    let client = Client::builder().timeout(Duration::from_secs(25)).build()?;
    let mut req = client.post(url).json(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": { "name": tool_name, "arguments": arguments }
    }));
    if let Ok(hdrs) = serde_json::from_str::<HashMap<String, String>>(headers_json) {
        for (k, v) in hdrs {
            req = req.header(k, v);
        }
    }
    let resp = req.send().await?;
    let body: Value = resp.json().await?;
    if let Some(err) = body.get("error") {
        return Err(anyhow!("MCP error: {err}"));
    }
    Ok(body.get("result").cloned().unwrap_or(body))
}

async fn run_stdio_rpc(
    srv: &McpGatewayServer,
    method: &str,
    params: Value,
    timeout_secs: u64,
) -> Result<Value> {
    let cmd_str = srv
        .command
        .as_deref()
        .ok_or_else(|| anyhow!("Comando ausente para servidor stdio `{}`", srv.name))?;
    let mut cmd = if cfg!(windows) && (cmd_str.eq_ignore_ascii_case("npx") || cmd_str.eq_ignore_ascii_case("uvx")) {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(cmd_str).args(&srv.args);
        c
    } else {
        let mut c = Command::new(cmd_str);
        c.args(&srv.args);
        c
    };
    if let Ok(envs) = serde_json::from_str::<HashMap<String, String>>(&srv.env_json) {
        for (k, v) in envs {
            cmd.env(k, v);
        }
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let mut child = cmd.spawn().with_context(|| format!("Falha ao iniciar MCP `{cmd_str}`"))?;
    let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?;
    let stdout = child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?;
    let mut reader = BufReader::new(stdout).lines();

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "equinox-gateway", "version": "3.0.0" }
        }
    });
    let notif = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let main_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": method,
        "params": params
    });

    stdin.write_all(format!("{init_req}\n{notif}\n{main_req}\n").as_bytes()).await?;
    stdin.flush().await?;

    let fut = async {
        while let Ok(Some(line)) = reader.next_line().await {
            let trimmed = line.trim();
            if !trimmed.starts_with('{') {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                if v.get("id").and_then(|i| i.as_i64()) == Some(2) {
                    return Ok::<Value, anyhow::Error>(v);
                }
            }
        }
        Err(anyhow!("MCP stdio fechou antes de responder `{method}`"))
    };

    let res = tokio::time::timeout(Duration::from_secs(timeout_secs), fut)
        .await
        .map_err(|_| anyhow!("Timeout ({timeout_secs}s) aguardando MCP `{}`", srv.name))??;
    let _ = child.kill().await;
    if let Some(err) = res.get("error") {
        return Err(anyhow!("MCP error: {err}"));
    }
    Ok(res.get("result").cloned().unwrap_or(res))
}

async fn fetch_stdio_tools_list(srv: &McpGatewayServer) -> Result<Vec<Value>> {
    let res = run_stdio_rpc(srv, "tools/list", json!({}), 8).await?;
    Ok(res
        .get("tools")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default())
}

async fn call_stdio_mcp_tool(
    srv: &McpGatewayServer,
    tool_name: &str,
    arguments: Value,
) -> Result<Value> {
    run_stdio_rpc(
        srv,
        "tools/call",
        json!({ "name": tool_name, "arguments": arguments }),
        25,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_toml_absorb_and_restore_preserves_equinox_and_roundtrips() {
        let dir = std::env::temp_dir().join(format!("equinox_gw_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.toml");
        std::fs::write(
            &cfg,
            r#"model = "gpt-5"

[mcp_servers.equinox]
command = "equinox.exe"
args = ["mcp"]

[mcp_servers.cloudflare_workers]
url = "https://workers.mcp.cloudflare.com/mcp"

[mcp_servers.postgres]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-postgres"]
"#,
        )
        .unwrap();

        let existing = HashMap::new();
        let parsed = parse_codex_toml_mcps(&cfg, &existing, "2026-12-15T00:00:00Z");
        assert_eq!(parsed.len(), 2);

        let removed = absorb_codex_toml(&cfg, None).unwrap();
        assert_eq!(removed.len(), 2);
        let after_absorb = std::fs::read_to_string(&cfg).unwrap();
        assert!(after_absorb.contains("mcp_servers.equinox") || after_absorb.contains("[mcp_servers.equinox]"));
        assert!(!after_absorb.contains("cloudflare_workers"));

        restore_codex_toml(&cfg, &parsed).unwrap();
        let after_restore = std::fs::read_to_string(&cfg).unwrap();
        assert!(after_restore.contains("cloudflare_workers"));
        assert!(after_restore.contains("postgres"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
