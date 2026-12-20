use crate::codemap;
use crate::config::EquinoxConfig;
use crate::db::{Db, NewMemory};
use crate::llm::LocalEngineManager;
use crate::telemetry;
use anyhow::{Result, anyhow};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::Path;
use tokio::sync::broadcast;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WikiPage {
    pub name: String,
    pub path: String,
    pub content: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WikiCompileResult {
    pub project: String,
    pub wiki_dir: String,
    pub pages_written: Vec<String>,
    pub used_local_gpu: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoMemResult {
    pub sessions_scanned: usize,
    pub sessions_ingested: usize,
    pub memories_created: usize,
    pub used_local_gpu: bool,
}

/// Lists existing Karpathy-style LLM Wiki pages in `<repo>/.equinox/wiki/`.
pub fn list_wiki_pages(repo_path: &str) -> Vec<WikiPage> {
    let dir = Path::new(repo_path).join(".equinox").join("wiki");
    if !dir.is_dir() {
        return vec![];
    }
    let order = ["index.md", "architecture.md", "decisions.md", "gotchas.md", "log.md"];
    let mut out = Vec::new();
    for fname in order {
        let p = dir.join(fname);
        if p.is_file() {
            let content = std::fs::read_to_string(&p).unwrap_or_default();
            let updated_at = p
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .map(chrono::DateTime::<Utc>::from)
                .map(|d| d.to_rfc3339())
                .unwrap_or_else(|| Utc::now().to_rfc3339());
            out.push(WikiPage {
                name: fname.to_string(),
                path: p.to_string_lossy().replace('\\', "/"),
                content,
                updated_at,
            });
        }
    }
    out
}

pub fn wiki_exists(repo_path: &str) -> bool {
    Path::new(repo_path)
        .join(".equinox")
        .join("wiki")
        .join("index.md")
        .is_file()
}

/// Compiles a living, compounding Karpathy-style LLM Wiki inside `<repo>/.equinox/wiki/`
/// combining CodeMap symbols, Shared Brain decisions, recent Handoffs, and local GPU synthesis ($0).
pub async fn compile_project_wiki(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    repo_path: &str,
    use_gpu: bool,
) -> Result<WikiCompileResult> {
    let root = Path::new(repo_path);
    if !root.is_dir() {
        return Err(anyhow!("Pasta do repositório não encontrada: {repo_path}"));
    }
    let project = root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("Projeto")
        .to_string();

    // 1. Refresh fast deterministic CodeMap (<150ms)
    let map_summary = codemap::build_code_map(repo_path).ok();

    // 2. Collect durable project memories, handoffs, and recent deliveries
    let mems = db.list_memories(Some(&project), None, 30).unwrap_or_default();
    let global_mems = db.list_memories(Some("global"), Some("decision"), 10).unwrap_or_default();
    let handoffs = db
        .list_session_handoffs(Some(&project), None, 6)
        .unwrap_or_default();
    let wos: Vec<_> = db
        .list_work_orders(40)
        .unwrap_or_default()
        .into_iter()
        .filter(|w| {
            w.repo_path
                .to_ascii_lowercase()
                .contains(&project.to_ascii_lowercase())
                && (w.status == "succeeded" || w.status == "applied")
        })
        .take(8)
        .collect();

    let now_str = Utc::now().format("%Y-%m-%d %H:%M UTC").to_string();

    let mut arch_md = format!(
        "# Arquitetura — {project}\n_Atualizado em {now_str} pelo Equinox LLM Wiki._\n\n"
    );
    if let Some(ref ms) = map_summary {
        arch_md.push_str(&format!(
            "- **Escopo indexado:** {} arquivos · {} símbolos · {} rotas (`{}`)\n\n",
            ms.files_scanned, ms.symbols_indexed, ms.routes_found, ms.map_path
        ));
        arch_md.push_str(&ms.markdown_preview);
        arch_md.push('\n');
    } else {
        arch_md.push_str("Ainda sem mapa de código indexado.\n");
    }

    let mut decisions_md = format!("# Decisões de Arquitetura — {project}\n\n");
    let decs: Vec<_> = mems
        .iter()
        .chain(global_mems.iter())
        .filter(|m| m.kind == "decision" || m.kind == "project" || m.pinned)
        .take(18)
        .collect();
    if decs.is_empty() {
        decisions_md.push_str("_Nenhuma decisão registrada ainda para este projeto._\n");
    } else {
        for m in decs {
            decisions_md.push_str(&format!(
                "### {} (`{}`)\n{}\n\n",
                m.title, m.source_provider, m.content
            ));
        }
    }

    let mut gotchas_md = format!("# Aprendizados & Armadilhas — {project}\n\n");
    let tips: Vec<_> = mems
        .iter()
        .filter(|m| m.kind == "preference" || m.kind == "handoff" || m.kind == "timeline")
        .take(12)
        .collect();
    if tips.is_empty() && handoffs.is_empty() {
        gotchas_md.push_str("_Sem armadilhas registradas ainda._\n");
    } else {
        for m in tips {
            gotchas_md.push_str(&format!("- **{}**: {}\n", m.title, m.content));
        }
        for h in handoffs.iter().take(4) {
            gotchas_md.push_str(&format!(
                "- **Handoff ({} → {})**: {} — próximo: {}\n",
                h.source_provider,
                h.target_provider,
                h.title,
                h.pending_next_steps.chars().take(180).collect::<String>()
            ));
        }
    }

    // Optional free local GPU executive synthesis for index.md
    let mut overview_blurb = format!(
        "Wiki viva do projeto **{project}** compilada automaticamente pelo Equinox para Claude, Codex e Antigravity consultarem antes de explorar arquivos crus."
    );
    let mut used_local_gpu = false;
    if use_gpu && !engine.should_defer_background_ollama().await {
        let prompt = format!(
            "Resuma em 3 bullets curtos em português do Brasil o estado atual e arquitetura do projeto `{project}` com base nos dados abaixo (sem prosa extra):\n\n{}\n\n{}",
            decisions_md.chars().take(1800).collect::<String>(),
            arch_md.chars().take(1800).collect::<String>()
        );
        let msgs = vec![
            json!({"role": "system", "content": "Você é o compilador de LLM Wiki do Equinox. Escreva apenas 3 bullets curtos e factuais em português."}),
            json!({"role": "user", "content": prompt}),
        ];
        // F-H01: LLM Wiki local GPU compiler MUST remain strictly loopback-only!
        if let Ok(resp) = engine.chat_loopback_only(&cfg.local_engine, &msgs, None, 0.2, 260).await {
            let trimmed = resp.content.trim();
            if !trimmed.is_empty() {
                overview_blurb = trimmed.to_string();
                used_local_gpu = true;
            }
        }
    }

    let index_md = format!(
        "# {project} — Equinox LLM Wiki\n_Última compilação: {now_str}_\n\n{overview_blurb}\n\n## Páginas\n- [architecture.md](./architecture.md) — Mapa de símbolos, rotas e módulos\n- [decisions.md](./decisions.md) — Decisões duráveis entre Claude, Codex e Antigravity\n- [gotchas.md](./gotchas.md) — Armadilhas resolvidas e handoffs recentes\n- [log.md](./log.md) — Histórico cronológico de entregas\n"
    );

    let wiki_dir = root.join(".equinox").join("wiki");
    std::fs::create_dir_all(&wiki_dir)?;
    std::fs::write(wiki_dir.join("index.md"), index_md)?;
    std::fs::write(wiki_dir.join("architecture.md"), arch_md)?;
    std::fs::write(wiki_dir.join("decisions.md"), decisions_md)?;
    std::fs::write(wiki_dir.join("gotchas.md"), gotchas_md)?;

    // Append-only log.md
    let log_path = wiki_dir.join("log.md");
    let mut log_existing = std::fs::read_to_string(&log_path)
        .unwrap_or_else(|_| format!("# Histórico — {project}\n\n"));
    let wo_note = if wos.is_empty() {
        "Wiki recompilada".to_string()
    } else {
        format!(
            "Wiki recompilada ({} entregas recentes: {})",
            wos.len(),
            wos.iter()
                .take(3)
                .map(|w| w.title.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        )
    };
    log_existing.push_str(&format!("- **{now_str}**: {wo_note}\n"));
    std::fs::write(&log_path, log_existing)?;

    let pages = vec![
        "index.md".to_string(),
        "architecture.md".to_string(),
        "decisions.md".to_string(),
        "gotchas.md".to_string(),
        "log.md".to_string(),
    ];
    let _ = db.log_event(
        "wiki",
        if used_local_gpu { "local" } else { "equinox" },
        &format!("LLM Wiki atualizada: {project}"),
        &format!("{} páginas em {}", pages.len(), wiki_dir.display()),
        0,
        0,
    );
    let _ = tx.send(json!({"type": "wiki_updated", "data": {"project": project}}).to_string());

    Ok(WikiCompileResult {
        project: project.clone(),
        wiki_dir: wiki_dir.to_string_lossy().replace('\\', "/"),
        pages_written: pages,
        used_local_gpu,
        message: format!("Wiki do projeto {project} compilada em .equinox/wiki/."),
    })
}

/// Passive cross-provider Auto-Mem (`claude-mem` style for Claude + Codex + Antigravity):
/// Watches recently settled sessions, distills durable lessons on the free local GPU ($0),
/// and persists them cleanly without agents having to remember `equinox_memory_save`.
pub async fn run_passive_auto_mem(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    use_gpu: bool,
) -> AutoMemResult {
    let sessions = tokio::task::spawn_blocking(|| telemetry::discover_live_sessions(12))
        .await
        .unwrap_or_default();

    let mut sessions_ingested = 0usize;
    let mut memories_created = 0usize;
    let mut used_local_gpu = false;

    for s in sessions.iter().take(6) {
        if s.is_active_now {
            continue; // Wait until the session settles briefly
        }
        let key = format!("{}:{}", s.provider, s.session_id);
        if db.is_session_ingested(&key, &s.last_active_at) {
            continue;
        }
        let raw_context = format!(
            "Projeto: {}\nProvider: {}\nObjetivo: {}\nResumo: {}\nArquivos alterados: {}",
            s.project,
            s.provider,
            s.recent_user_goal.chars().take(400).collect::<String>(),
            s.last_summary.chars().take(400).collect::<String>(),
            s.dirty_files_preview.join(", ")
        );
        if raw_context.trim().len() < 40 {
            let _ = db.mark_session_ingested(&key, &s.provider, &s.project, &s.last_active_at);
            continue;
        }

        let mut lesson_title: Option<String> = None;
        let mut lesson_body: Option<String> = None;

        if use_gpu && engine.should_defer_background_ollama().await {
            // Do NOT mark this session ingested while deferred for warm Magnitude — retry next pass.
            continue;
        }
        if use_gpu {
            let prompt = format!(
                "Extraia NO MÁXIMO 1 aprendizado técnico durável (decisão de arquitetura, correção ou progresso chave) desta sessão de código em português do Brasil.\nResponda APENAS JSON válido: {{\"title\":\"título curto <= 55 chars\",\"lesson\":\"1 frase clara <= 180 chars\"}}\n\n{raw_context}"
            );
            let msgs = vec![
                json!({"role": "system", "content": "Responda apenas JSON válido e conciso em português."}),
                json!({"role": "user", "content": prompt}),
            ];
            // F-H01: Passive Auto-Mem background distillation MUST remain strictly loopback-only!
            if let Ok(resp) = engine.chat_loopback_only(&cfg.local_engine, &msgs, None, 0.15, 180).await {
                if let Some(v) = parse_json(&resp.content) {
                    lesson_title = v.get("title").and_then(|x| x.as_str()).map(|x| x.trim().to_string());
                    lesson_body = v.get("lesson").and_then(|x| x.as_str()).map(|x| x.trim().to_string());
                    used_local_gpu = true;
                }
            }
        }

        if let (Some(t), Some(b)) = (lesson_title, lesson_body) {
            if !t.is_empty() && !b.is_empty() {
                let _ = db.insert_memory(NewMemory {
                    kind: "timeline".to_string(),
                    scope: s.project.clone(),
                    title: t,
                    content: b,
                    source_provider: s.provider.clone(),
                    tags: vec!["auto-mem".to_string()],
                    pinned: false,
                });
                memories_created += 1;
            }
        }
        let _ = db.mark_session_ingested(&key, &s.provider, &s.project, &s.last_active_at);
        sessions_ingested += 1;
        if sessions_ingested >= 3 {
            break;
        }
    }

    if memories_created > 0 {
        let _ = tx.send(json!({"type": "memory_updated", "data": {"auto_mem": memories_created}}).to_string());
    }

    AutoMemResult {
        sessions_scanned: sessions.len(),
        sessions_ingested,
        memories_created,
        used_local_gpu,
    }
}

fn parse_json(raw: &str) -> Option<serde_json::Value> {
    let t = raw.trim();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(t) {
        return Some(v);
    }
    let s = t.find('{')?;
    let e = t.rfind('}')?;
    serde_json::from_str::<serde_json::Value>(&t[s..=e]).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn project_wiki_compiles_five_markdown_pages_deterministically() {
        let dir = std::env::temp_dir().join(format!("equinox_wiki_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/app.ts"), "export function startServer() { return true; }\n").unwrap();
        let db = Db::open(&dir.join("test.db")).unwrap();
        let cfg = EquinoxConfig::default();
        let engine = LocalEngineManager::new(&cfg.local_engine);
        let (tx, _) = broadcast::channel(8);

        let res = compile_project_wiki(&db, &cfg, &engine, &tx, &dir.to_string_lossy(), false)
            .await
            .unwrap();
        assert_eq!(res.pages_written.len(), 5);
        assert!(wiki_exists(&dir.to_string_lossy()));
        let pages = list_wiki_pages(&dir.to_string_lossy());
        assert_eq!(pages.len(), 5);
        assert!(pages[0].name == "index.md");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
