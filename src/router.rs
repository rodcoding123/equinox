use crate::brain;
use crate::config::EquinoxConfig;
use crate::db::{ChatMessage, Db, MemoryItem, NewMemory};
use crate::llm::LocalEngineManager;
use crate::providers;
use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;
use tokio::sync::broadcast;
use walkdir::WalkDir;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HubChatResponse {
    pub user_message: ChatMessage,
    pub assistant_message: ChatMessage,
}

/// Unified conversational router:
/// - `auto`: tries free Local LLM first for everyday/simple/coding queries and seamlessly escalates
///   to the configured subscription provider (`claude`/`codex`/`gemini`) when complexity or local unavailability demands it.
/// - explicit `local` | `claude` | `codex` | `gemini`: sends directly with Shared Brain + recent thread history attached.
fn is_frontier_exhausted(p: &crate::adaptive::ProviderWeeklyQuota) -> bool {
    p.data_source != "estimated_api" && p.weekly_used_pct >= 98
}

/// P0-02: Read fresh warm cache when live and epoch matches the paired config snapshot;
/// otherwise run full telemetry (`compute_weekly_coordinator_with_epoch`) using the exact
/// `quota_epoch` captured alongside `cfg` so concurrent invalidation can NEVER republish stale quota data.
fn latest_weekly_coordinator(
    db: &Db,
    cfg: &EquinoxConfig,
    quota_epoch: u64,
) -> crate::adaptive::WeeklyCoordinatorSummary {
    if !cfg!(test) && EquinoxConfig::quota_cache_epoch() == quota_epoch {
        if let Some(hit) = crate::warm_cache::get("weekly_coordinator") {
            if !hit.stale {
                if let Ok(parsed) = serde_json::from_value::<crate::adaptive::WeeklyCoordinatorSummary>(hit.value) {
                    return parsed;
                }
            }
        }
    }
    crate::adaptive::compute_weekly_coordinator_with_epoch(db, cfg, quota_epoch)
}

/// P0-02: Enforce weekly quota eligibility at backend dispatch for Auto routing, escalation & direct mode!
fn resolve_eligible_frontier_provider_with_epoch(
    db: &Db,
    cfg: &EquinoxConfig,
    quota_epoch: u64,
) -> Option<String> {
    let preferred = cfg.routing.default_escalate_provider.trim().to_lowercase();
    let wq = latest_weekly_coordinator(db, cfg, quota_epoch);
    let is_ok = |prov: &str| {
        wq.providers
            .iter()
            .find(|p| p.provider.eq_ignore_ascii_case(prov))
            .map(|p| !is_frontier_exhausted(p))
            .unwrap_or(true)
    };
    if matches!(preferred.as_str(), "claude" | "codex" | "gemini") && is_ok(&preferred) {
        return Some(preferred);
    }
    if !wq.priority_provider.is_empty() && is_ok(&wq.priority_provider) {
        return Some(wq.priority_provider);
    }
    wq.providers
        .iter()
        .filter(|p| !is_frontier_exhausted(p))
        .min_by_key(|p| p.weekly_used_pct)
        .map(|p| p.provider.clone())
}

#[cfg(test)]
fn resolve_eligible_frontier_provider(db: &Db, cfg: &EquinoxConfig) -> Option<String> {
    resolve_eligible_frontier_provider_with_epoch(db, cfg, EquinoxConfig::quota_cache_epoch())
}

#[cfg(test)]
pub async fn hub_chat(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    mode: &str,
    prompt: &str,
    scope: Option<&str>,
) -> Result<HubChatResponse> {
    hub_chat_with_epoch(
        db,
        cfg,
        EquinoxConfig::quota_cache_epoch(),
        engine,
        tx,
        mode,
        prompt,
        scope,
    )
    .await
}

pub async fn hub_chat_with_epoch(
    db: &Db,
    cfg: &EquinoxConfig,
    quota_epoch: u64,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    mode: &str,
    prompt: &str,
    scope: Option<&str>,
) -> Result<HubChatResponse> {
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("Digite uma mensagem primeiro."));
    }

    // C10-H01: Normalize routing mode ONCE at entry so `"LOCAL"` uppercase matches explicit local
    // mode consistently across both `brain::build_compact_digest` and chat dispatch, and `"auto"`
    // NEVER receives local-private events or history!
    let mode_norm = match mode.trim().to_ascii_lowercase().as_str() {
        "local" => "local",
        "claude" => "claude",
        "codex" => "codex",
        "gemini" => "gemini",
        _ => "auto",
    };

    let history = db.list_chat_messages(6).unwrap_or_default();

    let digest_caller = if mode_norm == "local" {
        "local"
    } else {
        "frontier"
    };
    let digest = brain::build_compact_digest(db, scope, digest_caller, 2000)
        .map(|d| d.markdown)
        .unwrap_or_default();

    // N-M03 + C10-H01: Build separate history blocks so local-only chat turns are NEVER forwarded
    // across external frontier provider boundaries (`claude` / `codex` / `gemini`) OR injected into
    // `auto` mode triage (whose escalation routes to a frontier provider!).
    let build_history_block = |for_local: bool| -> String {
        let filtered: Vec<&ChatMessage> = history
            .iter()
            .filter(|m| {
                if for_local {
                    true
                } else {
                    !m.mode_requested.eq_ignore_ascii_case("local")
                        && !m.provider_used.eq_ignore_ascii_case("local")
                }
            })
            .collect();
        if filtered.is_empty() {
            return String::new();
        }
        let lines: Vec<String> = filtered
            .iter()
            .map(|m| {
                let who = if m.role == "user" { "Usuário" } else { &m.provider_used };
                let snippet: String = m.content.chars().take(400).collect();
                format!("[{who}]: {snippet}")
            })
            .collect();
        format!("\n## Conversa recente\n{}\n", lines.join("\n"))
    };
    let local_history_block = build_history_block(true);
    let frontier_history_block = build_history_block(false);

    let frontier_fallback = resolve_eligible_frontier_provider_with_epoch(db, cfg, quota_epoch);

    let (provider_used, route_reason, reply, local_tok, saved_tok) = match mode_norm {
        "local" => {
            let (text, ltok) = call_local_chat(cfg, engine, &digest, &local_history_block, trimmed, false).await?;
            let saved = ltok + 2500;
            (
                "local".to_string(),
                "Executado grátis no seu PC".to_string(),
                text,
                ltok,
                saved,
            )
        }
        "claude" | "codex" | "gemini" => {
            let wq = latest_weekly_coordinator(db, cfg, quota_epoch);
            if let Some(st) = wq.providers.iter().find(|p| p.provider.eq_ignore_ascii_case(mode_norm)) {
                if is_frontier_exhausted(st) {
                    return Err(anyhow!(
                        "{} atingiu o limite semanal ({}%). Escolha outra IA ou GPU local.",
                        st.label,
                        st.weekly_used_pct
                    ));
                }
            }
            let full = format!("{digest}{frontier_history_block}\n---\nPedido do usuário:\n{trimmed}");
            let text = providers::run_subscription_cli(cfg, mode_norm, &full, None).await?;
            (
                mode_norm.to_string(),
                format!("Executado via assinatura {mode_norm}"),
                text,
                0,
                0,
            )
        }
        _ => {
            // "auto" smart router — strictly uses frontier-safe digest & history AND honors weekly quota caps!
            if should_prefer_frontier_upfront(trimmed) {
                if let Some(ref fb) = frontier_fallback {
                    let full = format!("{digest}{frontier_history_block}\n---\nPedido do usuário:\n{trimmed}");
                    match providers::run_subscription_cli(cfg, fb, &full, None).await {
                        Ok(text) => (
                            fb.clone(),
                            format!("Pedido profundo — enviado direto para {fb}"),
                            text,
                            0,
                            0,
                        ),
                        Err(_) => {
                            // Fallback to local if subscription CLI failed
                            let (text, ltok) =
                                call_local_chat(cfg, engine, &digest, &frontier_history_block, trimmed, false).await?;
                            (
                                "local".to_string(),
                                "Assinatura indisponível — respondido grátis no PC".to_string(),
                                text,
                                ltok,
                                ltok + 2500,
                            )
                        }
                    }
                } else {
                    let (text, ltok) =
                        call_local_chat(cfg, engine, &digest, &frontier_history_block, trimmed, false).await?;
                    (
                        "local".to_string(),
                        "Todas as IAs na nuvem no limite semanal — respondido grátis na GPU local".to_string(),
                        text,
                        ltok,
                        ltok + 2500,
                    )
                }
            } else {
                // Try free local silicon first with frontier-safe history ONLY (`C10-H01`)!
                match call_local_chat(cfg, engine, &digest, &frontier_history_block, trimmed, true).await {
                    Ok((text, ltok)) if !text.trim_start().starts_with("ESCALATE:") => {
                        let saved = ltok + 3000;
                        (
                            "local".to_string(),
                            "Resolvido grátis no seu PC ($0 de assinatura)".to_string(),
                            text,
                            ltok,
                            saved,
                        )
                    }
                    other => {
                        // C10-H01: NEVER forward free-form local LLM `ESCALATE:` text or raw local
                        // diagnostics to external providers — use a fixed non-sensitive reason!
                        let local_err_detail = match other {
                            Ok(_) => "triagem local solicitou escalonamento".to_string(),
                            Err(e) => format!("IA local indisponível: {e}"),
                        };
                        let Some(ref fb) = frontier_fallback else {
                            return Err(anyhow!(
                                "IA local não conseguiu responder ({local_err_detail}) e todas as IAs na nuvem atingiram o limite semanal (≥98%)."
                            ));
                        };
                        let fixed_external_note =
                            "Triagem local solicitou reforço de provedor principal.";
                        let full = format!(
                            "{digest}{frontier_history_block}\n---\nNota da triagem local: {fixed_external_note}\n\nPedido do usuário:\n{trimmed}"
                        );
                        let text =
                            providers::run_subscription_cli(cfg, fb, &full, None)
                                .await
                                .map_err(|e| {
                                    anyhow!(
                                        "IA local não conseguiu responder ({local_err_detail}) e o fallback para {fb} falhou: {e}"
                                    )
                                })?;
                        (
                            fb.clone(),
                            format!("IA local pediu reforço — concluído via {fb}"),
                            text,
                            0,
                            0,
                        )
                    }
                }
            }
        }
    };

    // N-M03 + C10-H01: Persist normalized `mode_norm` ONLY AFTER execution succeeds (so a rejected
    // local-only prompt is NEVER persisted!) and redact local-private prompts from global events!
    let user_msg = db.insert_chat_message("user", mode_norm, &provider_used, "", trimmed, 0, 0)?;
    let assistant_msg = db.insert_chat_message(
        "assistant",
        mode_norm,
        &provider_used,
        &route_reason,
        &reply,
        local_tok,
        saved_tok,
    )?;

    let event_detail = if provider_used == "local" || mode_norm == "local" {
        "local_chat_turn (redacted for local privacy)".to_string()
    } else {
        trimmed.chars().take(160).collect::<String>()
    };
    let _ = db.log_event(
        if provider_used == "local" { "local_private" } else { "handoff" },
        &provider_used,
        &format!("Chat ({mode_norm} -> {provider_used})"),
        &event_detail,
        local_tok,
        saved_tok,
    );
    let _ = tx.send(json!({"type": "chat_updated", "data": {"id": assistant_msg.id}}).to_string());

    Ok(HubChatResponse {
        user_message: user_msg,
        assistant_message: assistant_msg,
    })
}

async fn call_local_chat(
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    digest: &str,
    history_block: &str,
    prompt: &str,
    allow_escalate: bool,
) -> Result<(String, i64)> {
    let escalate_hint = if allow_escalate {
        "Se a pergunta exigir acesso à internet em tempo real, análise profunda de múltiplos repositórios grandes ou raciocínio muito complexo além da sua capacidade local, responda começando exatamente com `ESCALATE:` seguido do motivo curto."
    } else {
        ""
    };
    let sys = format!(
        "Você é o assistente local do Equinox rodando no PC do usuário (custo zero). Responda em português de forma clara, direta e útil usando o contexto compartilhado abaixo. {escalate_hint}\n\n{digest}{history_block}"
    );
    let messages = vec![
        json!({"role": "system", "content": sys}),
        json!({"role": "user", "content": prompt}),
    ];
    let resp = engine
        .chat_loopback_only(&cfg.local_engine, &messages, None, 0.25, 2048)
        .await?;
    Ok((resp.content.trim().to_string(), resp.prompt_tokens + resp.completion_tokens))
}

pub fn should_prefer_frontier_upfront(prompt: &str) -> bool {
    let lower = prompt.to_lowercase();
    let heavy_signals = [
        "auditoria de segurança",
        "arquitetura completa",
        "masterplan",
        "pesquise na internet",
        "notícias de hoje",
        "preço atual",
    ];
    prompt.chars().count() > 1400 || heavy_signals.iter().any(|k| lower.contains(k))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsolidateResult {
    pub created: Vec<MemoryItem>,
    pub local_tokens: i64,
}

/// Hermes-style local memory consolidation ($0 subscription cost):
/// Reads recent cross-provider events & work orders and distills durable preferences/facts into Shared Brain.
pub async fn consolidate_brain_locally(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
) -> Result<ConsolidateResult> {
    let events = db.list_events(20)?;
    let work_orders = db.list_work_orders(10)?;
    let existing = db.list_memories(None, None, 20)?;

    if events.is_empty() && work_orders.is_empty() {
        return Ok(ConsolidateResult {
            created: vec![],
            local_tokens: 0,
        });
    }

    let ev_text: String = events
        .iter()
        .map(|e| format!("- [{} | {}] {}: {}", e.provider, e.kind, e.title, e.detail))
        .collect::<Vec<_>>()
        .join("\n");
    let wo_text: String = work_orders
        .iter()
        .map(|w| {
            format!(
                "- [{}] {} ({}) -> {}",
                w.status,
                w.title,
                w.repo_path,
                w.summary.as_deref().unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let existing_titles: String = existing
        .iter()
        .map(|m| format!("- [{}] {}", m.kind, m.title))
        .collect::<Vec<_>>()
        .join("\n");

    let prompt = format!(
        r#"Analise as atividades recentes abaixo e extraia NO MÁXIMO 3 memórias duráveis e úteis (preferências do operador, padrões de projeto ou estado importante) que AINDA NÃO existam nas memórias atuais.
Retorne EXCLUSIVAMENTE um JSON array válido no formato:
[{{"kind":"preference|decision|project","scope":"global ou nome-do-repo","title":"título curto","content":"resumo objetivo em 1-2 frases"}}]
Se não houver nada novo relevante, retorne [].

## Memórias já existentes (não duplicar):
{existing_titles}

## Eventos recentes:
{ev_text}

## Tarefas de código recentes:
{wo_text}"#
    );

    let messages = vec![
        json!({"role": "system", "content": "Você é o consolidador de memória do Equinox. Retorne apenas JSON array válido, sem markdown."}),
        json!({"role": "user", "content": prompt}),
    ];
    let resp = engine
        .chat_loopback_only(&cfg.local_engine, &messages, None, 0.1, 1024)
        .await?;
    let local_tokens = resp.prompt_tokens + resp.completion_tokens;

    let raw = extract_json_array(&resp.content);
    let parsed: Vec<Value> = serde_json::from_str(&raw).unwrap_or_default();

    let mut created = Vec::new();
    for item in parsed.into_iter().take(3) {
        let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
        let content = item.get("content").and_then(|v| v.as_str()).unwrap_or("").trim();
        if title.is_empty() || content.is_empty() {
            continue;
        }
        let kind = match item.get("kind").and_then(|v| v.as_str()).unwrap_or("decision") {
            "preference" | "project" | "decision" | "user_profile" | "handoff" => {
                item["kind"].as_str().unwrap().to_string()
            }
            _ => "decision".to_string(),
        };
        let scope = item
            .get("scope")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("global")
            .to_string();

        if let Ok(saved) = db.insert_memory(NewMemory {
            kind,
            scope,
            title: title.to_string(),
            content: content.to_string(),
            source_provider: "local".to_string(),
            tags: vec!["auto-learned".into()],
            pinned: false,
        }) {
            created.push(saved);
        }
    }

    let _ = db.log_event(
        "memory",
        "local",
        &format!("Consolidação automática: {} novas notas", created.len()),
        "Extraído localmente sem gastar assinatura.",
        local_tokens,
        local_tokens + 4000,
    );
    let _ = tx.send(json!({"type": "memory_updated", "data": {"count": created.len()}}).to_string());

    Ok(ConsolidateResult {
        created,
        local_tokens,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanReposResult {
    pub scanned: usize,
    pub projects: Vec<MemoryItem>,
}

/// Discovers active Git repositories under `root_path` (depth <= 3) and updates Shared Brain
/// with their path, active branch, detected stack, and last 3 commit subjects.
pub fn scan_git_projects(
    db: &Db,
    root_path: &str,
    tx: &broadcast::Sender<String>,
) -> Result<ScanReposResult> {
    let root = Path::new(root_path);
    if !root.exists() {
        return Err(anyhow!("Pasta não encontrada: {root_path}"));
    }

    let mut repos = Vec::new();
    for entry in WalkDir::new(root)
        .max_depth(3)
        .into_iter()
        .filter_entry(|e| {
            let n = e.file_name().to_string_lossy();
            !matches!(
                n.as_ref(),
                "node_modules" | "target" | ".equinox-worktrees" | "dist" | ".venv" | "vendor"
            )
        })
        .flatten()
    {
        if entry.file_type().is_dir() && entry.file_name() == ".git" {
            if let Some(repo_dir) = entry.path().parent() {
                repos.push(repo_dir.to_path_buf());
                if repos.len() >= 20 {
                    break;
                }
            }
        }
    }

    let mut projects = Vec::new();
    for repo in &repos {
        let name = repo
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("repo")
            .to_string();
        let branch = git_cmd(repo, &["rev-parse", "--abbrev-ref", "HEAD"])
            .unwrap_or_else(|| "unknown".into());
        let commits = git_cmd(repo, &["log", "-n", "3", "--pretty=format:%h %s"])
            .unwrap_or_else(|| "(sem commits)".into());
        let mut stack = Vec::new();
        if repo.join("Cargo.toml").exists() {
            stack.push("Rust");
        }
        if repo.join("package.json").exists() {
            stack.push("Node/TS");
        }
        if repo.join("pyproject.toml").exists() || repo.join("requirements.txt").exists() {
            stack.push("Python");
        }
        if repo.join("go.mod").exists() {
            stack.push("Go");
        }
        if repo.join("composer.json").exists() {
            stack.push("PHP");
        }
        let stack_label = if stack.is_empty() {
            "Projeto Git".to_string()
        } else {
            stack.join(" + ")
        };

        let content = format!(
            "Caminho: {}\nStack: {} | Branch atual: {}\nÚltimos commits:\n{}",
            repo.to_string_lossy(),
            stack_label,
            branch,
            commits
        );
        let tags: Vec<String> = stack.iter().map(|s| s.to_lowercase()).collect();
        if let Ok(mem) = db.upsert_project_memory(&name, &format!("Projeto {name} ({stack_label})"), &content, tags) {
            projects.push(mem);
        }
    }

    if !projects.is_empty() {
        let _ = db.log_event(
            "memory",
            "equinox",
            &format!("{} projetos Git indexados na Memória", projects.len()),
            root_path,
            0,
            0,
        );
        let _ = tx.send(json!({"type": "memory_updated", "data": {"scanned": projects.len()}}).to_string());
    }

    Ok(ScanReposResult {
        scanned: projects.len(),
        projects,
    })
}

fn git_cmd(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn extract_json_array(text: &str) -> String {
    if let (Some(start), Some(end)) = (text.find('['), text.rfind(']')) {
        if end >= start {
            return text[start..=end].to_string();
        }
    }
    "[]".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn router_classifies_simple_vs_heavy_prompts() {
        assert!(!should_prefer_frontier_upfront("Resuma esse texto em 3 bullets"));
        assert!(should_prefer_frontier_upfront(
            "Faça uma auditoria de segurança completa com masterplan"
        ));
    }

    #[tokio::test]
    async fn n_m03_rejected_local_chat_and_private_events_do_not_leak_to_frontier() {
        let dir = std::env::temp_dir().join(format!("equinox_nm03_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("nm03.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.local_engine.mode = "external".into();
        cfg.local_engine.endpoint = "https://remote-gateway.example/v1".into();
        cfg.local_engine.model = "remote-chat".into();
        let engine = LocalEngineManager::new_for_test(&cfg.local_engine, Some(16_384), None);
        let (tx, _) = broadcast::channel::<String>(8);

        // 1) Local chat against remote HTTPS primary MUST reject with 0 outbound attempts AND NOT
        //    persist the rejected private prompt into `chat_messages`!
        let err = hub_chat(
            &db,
            &cfg,
            &engine,
            &tx,
            "local",
            "LOCAL_PRIVATE_PROMPT_SECRET_9941",
            None,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.to_ascii_lowercase().contains("loopback")
                || err.contains("--local-only")
                || err.contains("remoto"),
            "N-M03: Local chat MUST fail closed against remote primary! got: {err}"
        );
        assert_eq!(engine.outbound_request_count(), 0);
        let persisted = db.list_chat_messages(10).unwrap();
        assert!(
            persisted.iter().all(|m| !m.content.contains("LOCAL_PRIVATE_PROMPT_SECRET_9941")),
            "N-M03: Rejected local prompt MUST NOT be persisted into shared chat history!"
        );

        // 2) Local-provider & context_compress events MUST NOT appear in external frontier digests!
        let _ = db.log_event(
            "local_private",
            "local",
            "Local ask",
            "SUPER_SECRET_LOCAL_EVENT_DETAIL",
            10,
            100,
        );
        let _ = db.log_event(
            "context_compress",
            "claude",
            "Compressor",
            "SUPER_SECRET_COMPRESS_QUESTION",
            10,
            100,
        );
        let frontier_digest = brain::build_compact_digest(&db, None, "claude", 4000).unwrap();
        assert!(
            !frontier_digest.markdown.contains("SUPER_SECRET_LOCAL_EVENT_DETAIL"),
            "N-M03: Local-private events MUST NOT leak into frontier digest!"
        );
        assert!(
            !frontier_digest.markdown.contains("SUPER_SECRET_COMPRESS_QUESTION"),
            "N-M03: context_compress events MUST NOT leak into frontier digest!"
        );
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn c10_h01_auto_escalation_and_uppercase_local_never_leak_canary() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir = std::env::temp_dir().join(format!("equinox_c10_h01_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("c10_h01.db")).unwrap();
        let capture_path = dir.join("captured_frontier_prompt.txt");

        // Mock loopback OpenAI-compatible local server:
        // - Turn 1 ("LOCAL"): returns normal local reply
        // - Turn 2 ("auto" triage): echoes `ESCALATE: Need additional context for PRIVATE_PROJECT_CANARY`
        //   AND records every request body so we verify auto-triage NEVER received the canary in history!
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let turn_counter = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen_auto_bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let tc = turn_counter.clone();
        let sab = seen_auto_bodies.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let tc = tc.clone();
                let sab = sab.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 32 * 1024];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let resp_body = if req.starts_with("GET /v1/models") {
                        r#"{"object":"list","data":[{"id":"local-canary-model"}]}"#.to_string()
                    } else {
                        let idx = tc.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if idx == 0 {
                            r#"{"choices":[{"message":{"role":"assistant","content":"Local answer about PRIVATE_PROJECT_CANARY"}}],"usage":{"prompt_tokens":10,"completion_tokens":10}}"#.to_string()
                        } else {
                            sab.lock().unwrap().push(req.clone());
                            r#"{"choices":[{"message":{"role":"assistant","content":"ESCALATE: Need additional context for PRIVATE_PROJECT_CANARY"}}],"usage":{"prompt_tokens":10,"completion_tokens":10}}"#.to_string()
                        }
                    };
                    let http = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = stream.write_all(http.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        // Cross-platform fake frontier CLI shim that captures stdin to `capture_path` and prints reply.
        let fake_cli = if cfg!(windows) {
            let p = dir.join("fake_claude.cmd");
            let script = format!(
                "@echo off\r\nfindstr \"^\" > \"{}\"\r\necho FRONTIER_ESCALATED_OK\r\n",
                capture_path.to_string_lossy()
            );
            std::fs::write(&p, script).unwrap();
            p
        } else {
            let p = dir.join("fake_claude.sh");
            let script = format!(
                "#!/bin/sh\ncat > \"{}\"\necho FRONTIER_ESCALATED_OK\n",
                capture_path.to_string_lossy()
            );
            std::fs::write(&p, script).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755));
            }
            p
        };

        let mut cfg = EquinoxConfig::default();
        cfg.local_engine.mode = "external".into();
        cfg.local_engine.endpoint = format!("http://127.0.0.1:{port}/v1");
        cfg.local_engine.model = "local-canary-model".into();
        cfg.routing.default_escalate_provider = "claude".into();
        cfg.providers.claude_bin = fake_cli.to_string_lossy().to_string();

        let engine = LocalEngineManager::new_for_test(&cfg.local_engine, Some(16_384), None);
        let (tx, _) = broadcast::channel::<String>(8);

        // Step 1: Complete an explicit uppercase `"LOCAL"` turn containing `PRIVATE_PROJECT_CANARY`.
        let r1 = hub_chat(
            &db,
            &cfg,
            &engine,
            &tx,
            "LOCAL",
            "Analyze PRIVATE_PROJECT_CANARY locally only",
            None,
        )
        .await
        .expect("C10-H01: Uppercase LOCAL mode MUST succeed locally!");
        assert_eq!(r1.assistant_message.provider_used, "local");
        assert_eq!(r1.user_message.mode_requested, "local");

        // Step 2: Submit ordinary request in `"auto"` mode -> local replies `ESCALATE: ... PRIVATE_PROJECT_CANARY`
        // -> escalates to frontier CLI (`fake_claude`).
        let r2 = hub_chat(
            &db,
            &cfg,
            &engine,
            &tx,
            "auto",
            "Explain Rust borrow checker basics",
            None,
        )
        .await
        .expect("C10-H01: Auto escalation to fake frontier CLI should succeed");
        assert_eq!(r2.assistant_message.provider_used, "claude");

        // Assert NEITHER auto-triage input NOR frontier CLI stdin EVER saw `PRIVATE_PROJECT_CANARY`!
        let auto_reqs = seen_auto_bodies.lock().unwrap().clone();
        assert!(!auto_reqs.is_empty(), "Expected local auto-triage request to run");
        assert!(
            auto_reqs.iter().all(|b| !b.contains("PRIVATE_PROJECT_CANARY")),
            "C10-H01: Auto-triage MUST NOT receive private local-only history! bodies={auto_reqs:?}"
        );
        let frontier_stdin = std::fs::read_to_string(&capture_path).unwrap_or_default();
        assert!(
            !frontier_stdin.is_empty(),
            "Expected fake frontier CLI to capture stdin prompt"
        );
        assert!(
            !frontier_stdin.contains("PRIVATE_PROJECT_CANARY"),
            "C10-H01: Automatic escalation MUST NEVER leak private local canary to frontier provider!\n{frontier_stdin}"
        );

        server.abort();
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn p0_02_router_skips_exhausted_default_provider_and_returns_none_when_all_exhausted() {
        let dir = std::env::temp_dir().join(format!("equinox_router_quota_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("test.db")).unwrap();
        let mut cfg = EquinoxConfig::default();
        cfg.routing.default_escalate_provider = "claude".into();
        let now_iso = chrono::Utc::now().to_rfc3339();
        let make_rep = |pct: f32| crate::config::ReportedQuotaSnapshot {
            used_pct: pct,
            reported_at: now_iso.clone(),
            source: "user_calibrated".into(),
            ..Default::default()
        };

        // Mark claude at 98% calibrated, codex at 35% calibrated, gemini at 100% calibrated
        cfg.weekly_quota.reported.insert("claude".into(), make_rep(98.0));
        cfg.weekly_quota.reported.insert("codex".into(), make_rep(35.0));
        cfg.weekly_quota.reported.insert("gemini".into(), make_rep(100.0));

        let picked = resolve_eligible_frontier_provider(&db, &cfg);
        assert_eq!(picked.as_deref(), Some("codex"), "Must skip exhausted default claude (98%) and pick codex (35%)");

        // Mark all 3 exhausted (>=98%) -> MUST return None
        cfg.weekly_quota.reported.insert("codex".into(), make_rep(99.0));
        let picked_none = resolve_eligible_frontier_provider(&db, &cfg);
        assert_eq!(picked_none, None, "Must return None when all frontier providers are >=98%");

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
