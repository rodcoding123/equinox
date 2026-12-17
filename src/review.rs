use crate::config::EquinoxConfig;
use crate::db::{AgentMessage, Db, ReviewCard};
use crate::llm::LocalEngineManager;
use crate::providers;
use anyhow::{Result, anyhow};
use chrono::Utc;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::Path;
use std::process::Command;
use tokio::sync::broadcast;
use uuid::Uuid;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GenerateReviewReq {
    pub repo_path: String,
    #[serde(default)]
    pub project: Option<String>,
    /// Optional Work Order ID to review instead of live git working tree
    #[serde(default)]
    pub work_order_id: Option<String>,
    /// "local" (default $0 GPU) | "codex" | "claude" | "gemini" (read-only peer reviewer)
    #[serde(default)]
    pub reviewer_engine: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CouncilReviewReq {
    pub repo_path: String,
    #[serde(default)]
    pub project: Option<String>,
    /// Calling/author provider ("claude" | "codex" | "gemini") — EXCLUDED so no AI grades its own homework!
    #[serde(default)]
    pub author_provider: Option<String>,
    /// Optional Work Order ID to review instead of live git working tree
    #[serde(default)]
    pub work_order_id: Option<String>,
    /// Optional explicit reviewer list; defaults to up to 2 available peer CLIs (+ local GPU fallback)
    #[serde(default)]
    pub reviewers: Vec<String>,
    /// Proactively notify `author_provider` in Equinox Inbox on disagreement/blocker (default true)
    #[serde(default = "default_true")]
    pub notify_author: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerReviewVote {
    pub reviewer: String,
    /// "safe" | "check" | "blocker" | "incomplete"
    pub verdict: String,
    pub headline_pt: String,
    pub changes_pt: Vec<String>,
    pub risks_pt: Vec<String>,
    pub duration_ms: i64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CouncilReviewResult {
    /// "unanimous_pass" | "disagreement" | "blocker" | "incomplete"
    pub consensus: String,
    pub disagreement_pt: Option<String>,
    pub card: ReviewCard,
    pub votes: Vec<PeerReviewVote>,
    pub notified_author: bool,
}

/// Redacts common secret tokens from diffs before sending them to any external peer CLI reviewer.
pub fn redact_secrets_in_diff(diff: &str) -> String {
    let patterns = [
        r"(?i)(sk_(?:live|test)_[A-Za-z0-9]{12,})",
        r"(?i)(rk_(?:live|test)_[A-Za-z0-9]{12,})",
        r"(?i)(pk_(?:live|test)_[A-Za-z0-9]{12,})",
        r"(gh[pousr]_[A-Za-z0-9_]{16,})",
        r"(AIza[0-9A-Za-z\-_]{20,})",
        r"(?i)(Bearer\s+[A-Za-z0-9\-._~+/]+=*)",
    ];
    let mut out = diff.to_string();
    for pat in patterns {
        if let Ok(re) = Regex::new(pat) {
            out = re.replace_all(&out, "[REDACTED_SECRET]").into_owned();
        }
    }
    out
}

fn extract_diff(
    db: &Db,
    repo_path: &str,
    work_order_id: Option<&str>,
) -> Result<(String, String, String, String)> {
    if let Some(wo_id) = work_order_id {
        let wo = db
            .get_work_order(wo_id)?
            .ok_or_else(|| anyhow!("Work Order `{wo_id}` não encontrado."))?;
        let d = wo.git_diff.unwrap_or_default();
        return Ok(("work_order".to_string(), wo.id, d, wo.title));
    }

    let root = Path::new(repo_path);
    if !root.is_dir() {
        return Err(anyhow!("Repositório não encontrado: {repo_path}"));
    }
    let stat = Command::new("git")
        .args(["-C", repo_path, "diff", "--stat", "HEAD"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    let diff = Command::new("git")
        .args(["-C", repo_path, "diff", "HEAD"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    Ok(("git_diff".to_string(), "HEAD".to_string(), diff, stat))
}

fn resolve_project_name(project: Option<&str>, repo_path: &str) -> String {
    project
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
        .or_else(|| {
            Path::new(repo_path)
                .file_name()
                .and_then(|s| s.to_str())
                .map(String::from)
        })
        .unwrap_or_else(|| "Projeto".to_string())
}

async fn run_single_peer_vote(
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    reviewer: &str,
    project: &str,
    repo_path: &str,
    stat_text: &str,
    redacted_diff: &str,
    static_risks: &[String],
) -> PeerReviewVote {
    let started = std::time::Instant::now();
    let diff_clip: String = redacted_diff.chars().take(12_000).collect();
    let prompt = format!(
        r#"Você é um Revisor Adversarial Independente (SOMENTE LEITURA) no Conselho Equinox.
Analise este diff buscando bugs reais, regressões, conflitos semânticos, vazamentos ou falhas de segurança. NÃO modifique nenhum arquivo.
Responda ESTRITAMENTE em JSON válido em português do Brasil:
{{"verdict":"safe|check|blocker","headline":"1 frase humana clara (<= 85 chars)","changes":["bullet curto 1","bullet curto 2"],"risks":["risco concreto com arquivo/motivo — ou [] se seguro"]}}

Projeto: {project}
Resumo stat:
{stat_text}

Diff (segredos redatados):
{diff_clip}"#
    );

    let ai_res: Result<String> = if reviewer == "local" {
        let msgs = vec![
            json!({"role": "system", "content": "Responda apenas JSON estrito em português natural e objetivo."}),
            json!({"role": "user", "content": prompt}),
        ];
        engine
            .chat(&cfg.local_engine, &msgs, None, 0.15, 450)
            .await
            .map(|r| r.content)
    } else {
        providers::run_readonly_review_cli(cfg, reviewer, &prompt, Some(repo_path), 75).await
    };

    let duration_ms = started.elapsed().as_millis() as i64;

    match ai_res {
        Err(err) => {
            // NEVER default to false "safe" on error/timeout! Fail closed to "incomplete".
            let mut risks = static_risks.to_vec();
            risks.push(format!(
                "Revisor `{reviewer}` não respondeu a tempo ({}). Revise manualmente antes de commitar.",
                err.to_string().chars().take(120).collect::<String>()
            ));
            PeerReviewVote {
                reviewer: reviewer.to_string(),
                verdict: "incomplete".to_string(),
                headline_pt: format!("Revisão de {reviewer} incompleta — requer conferência."),
                changes_pt: vec![],
                risks_pt: risks,
                duration_ms,
                error: Some(err.to_string()),
            }
        }
        Ok(raw_txt) => match parse_json(&raw_txt) {
            None => {
                // NEVER return false "safe" on malformed JSON!
                let mut risks = static_risks.to_vec();
                risks.push(format!(
                    "Revisor `{reviewer}` retornou resposta fora do formato JSON esperado — revisar manualmente."
                ));
                PeerReviewVote {
                    reviewer: reviewer.to_string(),
                    verdict: "incomplete".to_string(),
                    headline_pt: format!("Resposta malformada de {reviewer} — conferir manualmente."),
                    changes_pt: vec![],
                    risks_pt: risks,
                    duration_ms,
                    error: Some("Malformed JSON review response".to_string()),
                }
            }
            Some(v) => {
                let mut verdict = match v.get("verdict").and_then(|x| x.as_str()) {
                    Some("safe") => "safe".to_string(),
                    Some("check") => "check".to_string(),
                    Some("blocker") => "blocker".to_string(),
                    _ => "incomplete".to_string(),
                };
                if verdict == "safe" && !static_risks.is_empty() {
                    verdict = "check".to_string();
                }
                let headline_pt = v
                    .get("headline")
                    .and_then(|x| x.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("Parecer de {reviewer} sobre {project}"));
                let changes_pt = v
                    .get("changes")
                    .and_then(|x| x.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                            .filter(|s| !s.is_empty())
                            .take(4)
                            .collect()
                    })
                    .unwrap_or_default();
                let mut risks_pt: Vec<String> = v
                    .get("risks")
                    .and_then(|x| x.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                            .filter(|s| !s.is_empty())
                            .take(4)
                            .collect()
                    })
                    .unwrap_or_default();
                for sr in static_risks {
                    if !risks_pt.contains(sr) {
                        risks_pt.push(sr.clone());
                    }
                }
                PeerReviewVote {
                    reviewer: reviewer.to_string(),
                    verdict,
                    headline_pt,
                    changes_pt,
                    risks_pt,
                    duration_ms,
                    error: None,
                }
            }
        },
    }
}

/// Computes council consensus cleanly so disagreements and incomplete votes are NEVER hidden as "safe".
pub fn synthesize_council_consensus(votes: &[PeerReviewVote]) -> (&'static str, &'static str, Option<String>) {
    if votes.is_empty() {
        return (
            "incomplete",
            "check",
            Some("Nenhum revisor disponível respondeu.".to_string()),
        );
    }

    let blockers: Vec<&PeerReviewVote> = votes.iter().filter(|v| v.verdict == "blocker").collect();
    let checks: Vec<&PeerReviewVote> = votes.iter().filter(|v| v.verdict == "check").collect();
    let safes: Vec<&PeerReviewVote> = votes.iter().filter(|v| v.verdict == "safe").collect();
    let incompletes: Vec<&PeerReviewVote> = votes.iter().filter(|v| v.verdict == "incomplete").collect();

    if !blockers.is_empty() {
        let names = blockers
            .iter()
            .map(|v| v.reviewer.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let msg = if !safes.is_empty() {
            let safe_names = safes
                .iter()
                .map(|v| v.reviewer.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            format!("Divergência crítica: {names} apontou bloqueador enquanto {safe_names} aprovou.")
        } else {
            format!("Bloqueador apontado por {names} — corrija antes de commitar.")
        };
        return ("blocker", "blocker", Some(msg));
    }

    if !checks.is_empty() && !safes.is_empty() {
        let c_names = checks.iter().map(|v| v.reviewer.as_str()).collect::<Vec<_>>().join(", ");
        let s_names = safes.iter().map(|v| v.reviewer.as_str()).collect::<Vec<_>>().join(", ");
        return (
            "disagreement",
            "check",
            Some(format!("{c_names} discorda de {s_names} e pediu revisão de riscos antes de seguir.")),
        );
    }

    if !incompletes.is_empty() {
        let i_names = incompletes.iter().map(|v| v.reviewer.as_str()).collect::<Vec<_>>().join(", ");
        return (
            "incomplete",
            "check",
            Some(format!("Revisão incompleta em {i_names} — verifique antes de aprovar.")),
        );
    }

    if !checks.is_empty() {
        return (
            "disagreement",
            "check",
            Some("Revisores apontaram pontos de atenção antes do merge.".to_string()),
        );
    }

    ("unanimous_pass", "safe", None)
}

/// Generates a human-digestible 3-bullet Executive Review Card ("Driver -> Read-Only Reviewer").
/// Fails closed (`incomplete` -> `check` card) if the AI reviewer fails or returns malformed output.
pub async fn generate_review_card(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    req: GenerateReviewReq,
) -> Result<ReviewCard> {
    let project = resolve_project_name(req.project.as_deref(), &req.repo_path);
    let (source_kind, source_ref, diff_text, stat_text) =
        extract_diff(db, &req.repo_path, req.work_order_id.as_deref())?;

    let (files_changed, lines_added, lines_removed, changed_files) = parse_diff_metrics(&diff_text);
    let reviewer = req
        .reviewer_engine
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| matches!(s.as_str(), "local" | "codex" | "claude" | "gemini"))
        .unwrap_or_else(|| "local".to_string());

    let static_risks = static_risk_scan(&diff_text);

    let (verdict, headline_pt, changes_pt, risks_pt) = if diff_text.trim().is_empty() {
        (
            "safe".to_string(),
            format!("Sem alterações pendentes no git de {project}."),
            vec![],
            vec![],
        )
    } else {
        let redacted = redact_secrets_in_diff(&diff_text);
        let vote = run_single_peer_vote(
            cfg,
            engine,
            &reviewer,
            &project,
            &req.repo_path,
            &stat_text,
            &redacted,
            &static_risks,
        )
        .await;
        let card_verdict = if vote.verdict == "incomplete" {
            "check".to_string()
        } else {
            vote.verdict
        };
        let changes = if vote.changes_pt.is_empty() {
            changed_files
                .iter()
                .take(3)
                .map(|f| format!("Alterado `{f}`"))
                .collect()
        } else {
            vote.changes_pt
        };
        (card_verdict, vote.headline_pt, changes, vote.risks_pt)
    };

    let card = ReviewCard {
        id: format!("rev_{}", &Uuid::new_v4().simple().to_string()[..10]),
        project: project.clone(),
        repo_path: req.repo_path,
        source_kind,
        source_ref,
        reviewer_engine: reviewer,
        verdict,
        headline_pt,
        changes_pt,
        risks_pt,
        files_changed,
        lines_added,
        lines_removed,
        approved: false,
        created_at: Utc::now().to_rfc3339(),
    };
    db.insert_review_card(&card)?;
    let _ = tx.send(json!({"type": "review_updated", "data": {"id": card.id, "project": project}}).to_string());
    Ok(card)
}

/// Proactive Cross-Provider Adversarial Council Review:
/// Dispatches the redacted diff in PARALLEL READ-ONLY mode to 2 independent peer providers
/// (excluding `author_provider`), synthesizes consensus vs disagreement, persists the Council Card,
/// and proactively notifies `author_provider` in Equinox Inbox if any peer flags a blocker or risk.
pub async fn generate_adversarial_council_review(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    req: CouncilReviewReq,
) -> Result<CouncilReviewResult> {
    let project = resolve_project_name(req.project.as_deref(), &req.repo_path);
    let (source_kind, source_ref, diff_text, stat_text) =
        extract_diff(db, &req.repo_path, req.work_order_id.as_deref())?;
    let (files_changed, lines_added, lines_removed, changed_files) = parse_diff_metrics(&diff_text);
    let static_risks = static_risk_scan(&diff_text);

    // Pick up to 2 independent reviewers (NEVER the author alone!)
    let mut selected: Vec<String> = if !req.reviewers.is_empty() {
        req.reviewers
            .iter()
            .map(|r| r.trim().to_ascii_lowercase())
            .filter(|r| matches!(r.as_str(), "claude" | "codex" | "gemini" | "local"))
            .take(3)
            .collect()
    } else {
        providers::available_review_peers(cfg, req.author_provider.as_deref())
            .into_iter()
            .take(2)
            .collect()
    };
    if selected.is_empty() {
        selected.push("local".to_string());
    } else if selected.len() == 1 && selected[0] != "local" {
        selected.push("local".to_string());
    }

    let votes: Vec<PeerReviewVote> = if diff_text.trim().is_empty() {
        selected
            .iter()
            .map(|r| PeerReviewVote {
                reviewer: r.clone(),
                verdict: "safe".to_string(),
                headline_pt: format!("Sem alterações pendentes no git de {project}."),
                changes_pt: vec![],
                risks_pt: vec![],
                duration_ms: 0,
                error: None,
            })
            .collect()
    } else {
        let redacted = redact_secrets_in_diff(&diff_text);
        let futs = selected.iter().map(|rev| {
            run_single_peer_vote(
                cfg,
                engine,
                rev,
                &project,
                &req.repo_path,
                &stat_text,
                &redacted,
                &static_risks,
            )
        });
        futures_util::future::join_all(futs).await
    };

    let (consensus, card_verdict, disagreement_pt) = synthesize_council_consensus(&votes);
    let reviewer_label = format!("council:{}", selected.join("+"));

    let headline_pt = disagreement_pt.clone().unwrap_or_else(|| {
        if files_changed == 0 {
            format!("Conselho ({}) · sem alterações pendentes em {project}.", selected.join(" + "))
        } else {
            format!(
                "Consenso unânime ({}) · {files_changed} arq. revisados em {project}.",
                selected.join(" + ")
            )
        }
    });

    let mut changes_pt: Vec<String> = Vec::new();
    let mut risks_pt: Vec<String> = Vec::new();
    for v in &votes {
        changes_pt.push(format!("[{}: {}] {}", v.reviewer, v.verdict, v.headline_pt));
        for r in &v.risks_pt {
            let tagged = format!("[{}] {}", v.reviewer, r);
            if !risks_pt.contains(&tagged) {
                risks_pt.push(tagged);
            }
        }
    }
    if changes_pt.is_empty() {
        changes_pt = changed_files
            .iter()
            .take(3)
            .map(|f| format!("Alterado `{f}`"))
            .collect();
    }

    let card = ReviewCard {
        id: format!("rev_{}", &Uuid::new_v4().simple().to_string()[..10]),
        project: project.clone(),
        repo_path: req.repo_path.clone(),
        source_kind: format!("council_{source_kind}"),
        source_ref,
        reviewer_engine: reviewer_label,
        verdict: card_verdict.to_string(),
        headline_pt,
        changes_pt: changes_pt.into_iter().take(6).collect(),
        risks_pt: risks_pt.clone().into_iter().take(6).collect(),
        files_changed,
        lines_added,
        lines_removed,
        approved: false,
        created_at: Utc::now().to_rfc3339(),
    };
    db.insert_review_card(&card)?;

    // Proactive peer feedback: notify author_provider via Equinox Inbox if Council flagged risks/disagreements
    let mut notified_author = false;
    if req.notify_author && consensus != "unanimous_pass" {
        if let Some(author) = req.author_provider.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let body = format!(
                "Conselho Adversarial ({}) revisou `{project}` (consenso: `{consensus}`).\n{}\nRiscos:\n{}",
                selected.join(" + "),
                disagreement_pt.as_deref().unwrap_or(""),
                risks_pt
                    .iter()
                    .take(5)
                    .map(|r| format!("- {r}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            let msg = AgentMessage {
                id: format!("msg_{}", &Uuid::new_v4().simple().to_string()[..10]),
                from_provider: "equinox_council".to_string(),
                to_provider: author.to_ascii_lowercase(),
                project: project.clone(),
                subject: format!("[Conselho Adversarial] {project}: {consensus}"),
                body,
                thread_id: format!("thr_{}", &Uuid::new_v4().simple().to_string()[..8]),
                status: "unread".to_string(),
                created_at: Utc::now().to_rfc3339(),
            };
            if db.insert_agent_message(&msg).is_ok() {
                notified_author = true;
                let _ = tx.send(json!({"type": "message_updated", "data": {"id": msg.id}}).to_string());
            }
        }
    }

    let _ = tx.send(
        json!({
            "type": "review_updated",
            "data": {"id": card.id, "project": project, "consensus": consensus}
        })
        .to_string(),
    );

    Ok(CouncilReviewResult {
        consensus: consensus.to_string(),
        disagreement_pt,
        card,
        votes,
        notified_author,
    })
}

fn parse_diff_metrics(diff: &str) -> (i64, i64, i64, Vec<String>) {
    let mut files = Vec::new();
    let mut added = 0i64;
    let mut removed = 0i64;
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("+++ b/") {
            let f = rest.trim().to_string();
            if !files.contains(&f) {
                files.push(f);
            }
        } else if line.starts_with('+') && !line.starts_with("+++") {
            added += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            removed += 1;
        }
    }
    (files.len() as i64, added, removed, files)
}

fn static_risk_scan(diff: &str) -> Vec<String> {
    let mut risks = Vec::new();
    let mut has_console_log = false;
    let mut has_unsafe_delete = false;
    let mut has_secret_hint = false;
    for line in diff.lines() {
        if !line.starts_with('+') || line.starts_with("+++") {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.contains("console.log(") {
            has_console_log = true;
        }
        if lower.contains("delete from ") && !lower.contains("where ") {
            has_unsafe_delete = true;
        }
        if (lower.contains("api_key = \"") || lower.contains("sk_live_") || lower.contains("sk-"))
            && !lower.contains("example")
        {
            has_secret_hint = true;
        }
    }
    if has_unsafe_delete {
        risks.push("Detectado `DELETE FROM` sem cláusula `WHERE` em linha adicionada.".into());
    }
    if has_secret_hint {
        risks.push("Possível segredo/chave hardcoded em linha adicionada — verifique antes de commitar.".into());
    }
    if has_console_log {
        risks.push("Há `console.log` de debug adicionado no diff.".into());
    }
    risks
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

    #[test]
    fn diff_metrics_and_static_risk_scan_catch_real_hazards() {
        let sample = "+++ b/src/db.rs\n+DELETE FROM users;\n+console.log('dbg');\n-old line\n";
        let (f, a, r, names) = parse_diff_metrics(sample);
        assert_eq!(f, 1);
        assert_eq!(a, 2);
        assert_eq!(r, 1);
        assert_eq!(names[0], "src/db.rs");
        let risks = static_risk_scan(sample);
        assert!(risks.iter().any(|x| x.contains("DELETE FROM")));
        assert!(risks.iter().any(|x| x.contains("console.log")));
    }

    #[test]
    fn redacts_secrets_and_never_returns_false_safe_on_disagreement_or_incomplete() {
        let dirty = "+const key = 'sk_live_1234567890abcdef';\n+Authorization: Bearer abcdef123456\n";
        let clean = redact_secrets_in_diff(dirty);
        assert!(!clean.contains("sk_live_"));
        assert!(!clean.contains("abcdef123456"));
        assert!(clean.contains("[REDACTED_SECRET]"));

        let split = vec![
            PeerReviewVote {
                reviewer: "claude".into(),
                verdict: "safe".into(),
                headline_pt: "ok".into(),
                changes_pt: vec![],
                risks_pt: vec![],
                duration_ms: 10,
                error: None,
            },
            PeerReviewVote {
                reviewer: "codex".into(),
                verdict: "blocker".into(),
                headline_pt: "bug".into(),
                changes_pt: vec![],
                risks_pt: vec!["race condition".into()],
                duration_ms: 12,
                error: None,
            },
        ];
        let (cons, card_v, msg) = synthesize_council_consensus(&split);
        assert_eq!(cons, "blocker");
        assert_eq!(card_v, "blocker");
        assert!(msg.unwrap_or_default().contains("Divergência"));

        let partial = vec![PeerReviewVote {
            reviewer: "codex".into(),
            verdict: "incomplete".into(),
            headline_pt: "timeout".into(),
            changes_pt: vec![],
            risks_pt: vec![],
            duration_ms: 75_000,
            error: Some("timeout".into()),
        }];
        let (cons2, card_v2, _) = synthesize_council_consensus(&partial);
        assert_eq!(cons2, "incomplete");
        assert_eq!(card_v2, "check");
    }
}
