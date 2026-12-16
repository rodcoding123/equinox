use crate::config::EquinoxConfig;
use crate::db::{Db, ReviewCard};
use crate::llm::LocalEngineManager;
use crate::providers;
use anyhow::{Result, anyhow};
use chrono::Utc;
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
    /// "local" (default $0 GPU) | "codex" | "claude" | "gemini" (adversarial peer reviewer)
    #[serde(default)]
    pub reviewer_engine: Option<String>,
}

/// Generates a human-digestible 3-bullet Executive Review Card ("Driver -> Reviewer")
/// so the user understands an 800-line diff in 10 seconds before approving or merging.
pub async fn generate_review_card(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    req: GenerateReviewReq,
) -> Result<ReviewCard> {
    let root = Path::new(&req.repo_path);
    let project = req
        .project
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            root.file_name()
                .and_then(|s| s.to_str())
                .map(String::from)
        })
        .unwrap_or_else(|| "Projeto".to_string());

    let (source_kind, source_ref, diff_text, stat_text) = if let Some(ref wo_id) = req.work_order_id {
        let wo = db
            .get_work_order(wo_id)?
            .ok_or_else(|| anyhow!("Work Order `{wo_id}` não encontrado."))?;
        let d = wo.git_diff.unwrap_or_default();
        ("work_order".to_string(), wo.id, d, wo.title)
    } else {
        if !root.is_dir() {
            return Err(anyhow!("Repositório não encontrado: {}", req.repo_path));
        }
        let stat = Command::new("git")
            .args(["-C", &req.repo_path, "diff", "--stat", "HEAD"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default();
        let diff = Command::new("git")
            .args(["-C", &req.repo_path, "diff", "HEAD"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default();
        ("git_diff".to_string(), "HEAD".to_string(), diff, stat)
    };

    let (files_changed, lines_added, lines_removed, changed_files) = parse_diff_metrics(&diff_text);
    let reviewer = req
        .reviewer_engine
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| matches!(s.as_str(), "local" | "codex" | "claude" | "gemini"))
        .unwrap_or_else(|| "local".to_string());

    let mut verdict = "safe".to_string();
    let mut headline_pt = if files_changed == 0 {
        format!("Sem alterações pendentes no git de {project}.")
    } else {
        format!(
            "{files_changed} arquivo(s) alterado(s) em {project} (+{lines_added}/-{lines_removed} linhas)"
        )
    };
    let mut changes_pt: Vec<String> = changed_files
        .iter()
        .take(3)
        .map(|f| format!("Alterado `{f}`"))
        .collect();
    let mut risks_pt: Vec<String> = static_risk_scan(&diff_text);
    if !risks_pt.is_empty() {
        verdict = "check".to_string();
    }

    if !diff_text.trim().is_empty() {
        let diff_clip: String = diff_text.chars().take(12_000).collect();
        let prompt = format!(
            r#"Você é o Revisor Executivo do Equinox. Um humano ocupado precisa entender este diff em 10 segundos sem ler código cru.
Responda ESTRITAMENTE em JSON válido em português do Brasil:
{{"verdict":"safe|check|blocker","headline":"1 frase humana clara (<= 85 chars) do que mudou","changes":["bullet curto 1","bullet curto 2","bullet curto 3"],"risks":["risco concreto se houver — ou lista vazia []"]}}

Projeto: {project}
Resumo stat:
{stat_text}

Diff:
{diff_clip}"#
        );

        let raw_ai: Option<String> = if reviewer == "local" {
            let msgs = vec![
                json!({"role": "system", "content": "Responda apenas JSON estrito em português natural e objetivo."}),
                json!({"role": "user", "content": prompt}),
            ];
            engine
                .chat(&cfg.local_engine, &msgs, None, 0.15, 420)
                .await
                .ok()
                .map(|r| r.content)
        } else {
            providers::run_subscription_cli(cfg, &reviewer, &prompt, Some(&req.repo_path))
                .await
                .ok()
        };

        if let Some(txt) = raw_ai {
            if let Some(v) = parse_json(&txt) {
                if let Some(vd) = v.get("verdict").and_then(|x| x.as_str()) {
                    if matches!(vd, "safe" | "check" | "blocker") {
                        verdict = vd.to_string();
                    }
                }
                if let Some(hl) = v.get("headline").and_then(|x| x.as_str()) {
                    if !hl.trim().is_empty() {
                        headline_pt = hl.trim().to_string();
                    }
                }
                if let Some(arr) = v.get("changes").and_then(|x| x.as_array()) {
                    let parsed: Vec<String> = arr
                        .iter()
                        .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                        .take(4)
                        .collect();
                    if !parsed.is_empty() {
                        changes_pt = parsed;
                    }
                }
                if let Some(arr) = v.get("risks").and_then(|x| x.as_array()) {
                    risks_pt = arr
                        .iter()
                        .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                        .take(4)
                        .collect();
                }
            }
        }
    }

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
        if (lower.contains("api_key = \"") || lower.contains("sk-")) && !lower.contains("example") {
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
}
