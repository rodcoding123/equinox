use crate::db::{Db, MemoryItem, NewMemory, TransitEvent};
use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextDigest {
    pub scope: String,
    pub caller_provider: String,
    pub markdown: String,
    pub included_memories: usize,
    pub recent_events: usize,
    pub approx_tokens: usize,
}

pub fn seed_defaults_if_empty(db: &Db) -> Result<()> {
    if db.memory_count()? > 0 {
        return Ok(());
    }
    db.insert_memory(NewMemory {
        kind: "user_profile".into(),
        scope: "global".into(),
        title: "Perfil de trabalho e política de economia".into(),
        content: "Usuário avançado com múltiplas IAs (Claude, Codex, Gemini + GPU local). Prefere planejar arquitetura nos modelos frontier e delegar implementação granular, testes e triagens rotineiras para o modelo local do Equinox.".into(),
        source_provider: "equinox".into(),
        tags: vec!["perfil".into(), "economia".into()],
        pinned: true,
    })?;
    db.insert_memory(NewMemory {
        kind: "preference".into(),
        scope: "global".into(),
        title: "Continuidade entre IAs (Handoff)".into(),
        content: "Ao terminar mudanças importantes, salvar um resumo curto via equinox_memory_save (branch, arquivos alterados, testes e próximo passo) para que Claude, Codex, Gemini e a IA local continuem sem retrabalho.".into(),
        source_provider: "equinox".into(),
        tags: vec!["handoff".into(), "tokens".into()],
        pinned: true,
    })?;
    Ok(())
}

pub fn build_compact_digest(
    db: &Db,
    scope: Option<&str>,
    caller_provider: &str,
    max_chars: usize,
) -> Result<ContextDigest> {
    build_compact_digest_for_repo(db, scope, None, caller_provider, max_chars)
}

/// Repo-scoped compact digest: when `repo_filter` is provided (e.g. by the local worker harness),
/// active File Leases and local-worker unread inbox items are strictly filtered to the target repo
/// so unrelated projects (like Hearthbar `.gd` leases) never pollute another repo's prompt budget!
pub fn build_compact_digest_for_repo(
    db: &Db,
    scope: Option<&str>,
    repo_filter: Option<&str>,
    caller_provider: &str,
    max_chars: usize,
) -> Result<ContextDigest> {
    let effective_scope = scope
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("global");

    let memories: Vec<MemoryItem> = db.list_memories(Some(effective_scope), None, 24)?;
    // H-02 + N-M03: Global transit bus events contain unscoped cross-repo lease patterns and
    // local-private operational details — NEVER include them for repo-scoped digests, AND when
    // assembling context for external frontier providers (`caller != "local"`), exclude `local`
    // and `context_compress` events so local prompts/queries never leak across provider boundaries!
    let events: Vec<TransitEvent> = if repo_filter.map(str::trim).filter(|s| !s.is_empty()).is_some() {
        Vec::new()
    } else {
        let is_local_caller = caller_provider.eq_ignore_ascii_case("local");
        db.list_events(12)?
            .into_iter()
            .filter(|e| {
                is_local_caller
                    || (!e.provider.eq_ignore_ascii_case("local")
                        && !e.kind.eq_ignore_ascii_case("context_compress")
                        && !e.kind.eq_ignore_ascii_case("local_private"))
            })
            .collect()
    };

    let mut md = String::new();
    md.push_str(&format!(
        "# Equinox Shared Context (scope: `{}` | caller: `{}`)\n\n",
        effective_scope, caller_provider
    ));

    // Put live Unread Inbox + Active File Leases FIRST so max_chars truncation NEVER drops
    // cross-provider directives, Overwatch alerts, or active file locks!
    let orch_snippet = crate::orchestrator::build_orchestrator_context_snippet_for_repo(
        db,
        caller_provider,
        repo_filter,
    );
    if !orch_snippet.is_empty() {
        md.push_str(orch_snippet.trim_start_matches('\n'));
        md.push('\n');
    }

    let profiles: Vec<&MemoryItem> = memories
        .iter()
        .filter(|m| m.kind == "user_profile" || m.kind == "preference")
        .collect();
    if !profiles.is_empty() {
        md.push_str("## Operator Profile & Preferences\n");
        for m in profiles.iter().take(6) {
            md.push_str(&format!("- **{}**: {}\n", m.title, compact_line(&m.content, 240)));
        }
        md.push('\n');
    }

    let project_notes: Vec<&MemoryItem> = memories
        .iter()
        .filter(|m| m.kind == "project" || m.kind == "decision")
        .collect();
    if !project_notes.is_empty() {
        md.push_str("## Active Project Context & Decisions\n");
        for m in project_notes.iter().take(8) {
            md.push_str(&format!(
                "- [{} | via {}] **{}**: {}\n",
                m.scope,
                m.source_provider,
                m.title,
                compact_line(&m.content, 260)
            ));
        }
        md.push('\n');
    }

    let handoffs: Vec<&MemoryItem> = memories
        .iter()
        .filter(|m| m.kind == "handoff" || m.kind == "timeline")
        .collect();
    if !handoffs.is_empty() {
        md.push_str("## Recent Cross-Provider Handoffs\n");
        for m in handoffs.iter().take(6) {
            md.push_str(&format!(
                "- ({} @ {}) **{}**: {}\n",
                m.source_provider,
                &m.updated_at[..m.updated_at.len().min(16)],
                m.title,
                compact_line(&m.content, 220)
            ));
        }
        md.push('\n');
    }

    if !events.is_empty() {
        md.push_str("## Live Cross-Provider Transit Bus\n");
        for e in events.iter().take(8) {
            md.push_str(&format!(
                "- [{} | {}] {} — {}\n",
                e.provider,
                e.kind,
                e.title,
                compact_line(&e.detail, 140)
            ));
        }
    }

    if md.len() > max_chars {
        let mut end = max_chars;
        while !md.is_char_boundary(end) && end > 0 {
            end -= 1;
        }
        md.truncate(end);
        md.push_str("\n…(truncated; use equinox_memory_search for deeper lookup)\n");
    }

    let approx_tokens = (md.len() / 4).max(1);
    Ok(ContextDigest {
        scope: effective_scope.to_string(),
        caller_provider: caller_provider.to_string(),
        markdown: md,
        included_memories: memories.len(),
        recent_events: events.len().min(8),
        approx_tokens,
    })
}

fn compact_line(text: &str, max_len: usize) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= max_len {
        one_line
    } else {
        let truncated: String = one_line.chars().take(max_len).collect();
        format!("{truncated}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_truncates_utf8_safely_without_panicking() {
        let dir = std::env::temp_dir().join(format!("equinox_brain_{}", uuid::Uuid::new_v4()));
        let db = Db::open(&dir.join("brain.db")).expect("open temp db");
        db.insert_memory(NewMemory {
            kind: "user_profile".into(),
            scope: "global".into(),
            title: "Perfil".into(),
            content: "Configurações avançadas de delegação e memória compartilhada com acentuação: ç, ã, õ, é, ê, ú — repetido várias vezes para forçar truncamento seguro.".into(),
            source_provider: "equinox".into(),
            tags: vec![],
            pinned: true,
        })
        .expect("insert memory");

        let digest = build_compact_digest(&db, Some("global"), "claude", 180).expect("digest");
        assert!(digest.markdown.contains("truncated"));
        assert!(digest.included_memories >= 1);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_line_collapses_whitespace_and_adds_ellipsis() {
        assert_eq!(compact_line("  olá\n   mundo\t  equinox  ", 10), "olá mundo …");
        assert_eq!(compact_line("ok", 10), "ok");
    }

    #[test]
    fn repo_scoped_digest_isolates_same_basename_repos_and_excludes_global_transit_bus() {
        let dir = std::env::temp_dir().join(format!("equinox_brain_iso_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("brain.db")).unwrap();
        let (tx, _) = tokio::sync::broadcast::channel(8);

        let _ = crate::orchestrator::acquire_file_leases(
            &db,
            &tx,
            crate::orchestrator::AcquireLeaseReq {
                repo_path: "D:/CompanyB/Equinox".into(),
                files: vec!["src/secret_repo_b_ledger.rs".into()],
                literal_files: vec![],
                holder_provider: "claude".into(),
                holder_session: Some("b1".into()),
                reason: Some("Repo B private work".into()),
                ttl_mins: Some(20),
            },
        )
        .unwrap();
        let _ = crate::orchestrator::send_agent_message(
            &db,
            &tx,
            crate::orchestrator::SendAgentMsgReq {
                from_provider: "claude".into(),
                to_provider: "local".into(),
                project: Some("D:/CompanyB/Equinox".into()),
                subject: "SECRET_REPO_B_SUBJECT".into(),
                body: "Confidential repo B excerpt".into(),
                thread_id: None,
                kind: None,
                session_outcome: None,
                session_claim_token: None,
            },
        )
        .unwrap();
        let _ = crate::orchestrator::acquire_file_leases(
            &db,
            &tx,
            crate::orchestrator::AcquireLeaseReq {
                repo_path: "D:/CompanyA/Equinox".into(),
                files: vec!["src/repo_a_feature.rs".into()],
                literal_files: vec![],
                holder_provider: "codex".into(),
                holder_session: Some("a1".into()),
                reason: Some("Repo A task".into()),
                ttl_mins: Some(20),
            },
        )
        .unwrap();

        let digest_a = build_compact_digest_for_repo(
            &db,
            Some("CompanyA"),
            Some("D:/CompanyA/Equinox"),
            "local",
            4000,
        )
        .unwrap();

        assert!(digest_a.markdown.contains("src/repo_a_feature.rs"));
        assert!(
            !digest_a.markdown.contains("secret_repo_b_ledger.rs"),
            "H-02: Repo B lease MUST NOT leak via leases or Transit Bus!\n{}",
            digest_a.markdown
        );
        assert!(
            !digest_a.markdown.contains("SECRET_REPO_B_SUBJECT")
                && !digest_a.markdown.contains("Confidential repo B excerpt"),
            "H-02: Repo B mail MUST NOT leak via Inbox or Transit Bus!\n{}",
            digest_a.markdown
        );
        assert!(
            !digest_a.markdown.contains("Live Cross-Provider Transit Bus"),
            "H-02: Unscoped Transit Bus MUST be omitted in repo-scoped digests!"
        );

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
