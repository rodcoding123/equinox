use crate::config::EquinoxConfig;
use crate::db::{AgentMessage, Db, ReviewCard};
use crate::llm::LocalEngineManager;
use crate::providers;
use crate::warm_cache;
use anyhow::{Result, anyhow};
use chrono::{DateTime, Duration, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use tokio::sync::broadcast;
use uuid::Uuid;

const REVIEW_DIFF_CLIP_CHARS: usize = 24_000;
const UNTRACKED_PREVIEW_MAX_FILES: usize = 6;
const UNTRACKED_PREVIEW_MAX_BYTES: usize = 4_000;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GenerateReviewReq {
    pub repo_path: String,
    #[serde(default)]
    pub project: Option<String>,
    /// Optional Work Order ID to review instead of live git working tree
    #[serde(default)]
    pub work_order_id: Option<String>,
    /// "local" (default $0 GPU) | "codex" | "claude" (strictly isolated read-only peer reviewer)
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
    /// Optional explicit reviewer list; defaults to up to 2 verified isolated peer CLIs (+ local GPU fallback)
    #[serde(default)]
    pub reviewers: Vec<String>,
    /// Proactively notify `author_provider` in Equinox Inbox on disagreement/blocker (default true)
    #[serde(default = "default_true")]
    pub notify_author: bool,
    /// Force local GPU only (never transmit diff to external subscription CLIs)
    #[serde(default)]
    pub local_only: bool,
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
    /// "unanimous_pass" | "single_pass" | "partial_pass" | "disagreement" | "blocker" | "incomplete"
    pub consensus: String,
    pub disagreement_pt: Option<String>,
    pub card: ReviewCard,
    pub votes: Vec<PeerReviewVote>,
    pub notified_author: bool,
    pub coverage_pct: u8,
    pub files_covered: usize,
    pub files_total: usize,
    pub untracked_files: Vec<String>,
    pub diff_fingerprint: String,
    pub deduplicated: bool,
}

#[derive(Debug, Clone)]
struct ExtractedDiff {
    source_kind: String,
    source_ref: String,
    canonical_repo: String,
    diff_text: String,
    stat_text: String,
    files_changed: i64,
    lines_added: i64,
    lines_removed: i64,
    changed_files: Vec<String>,
    untracked_files: Vec<String>,
    fingerprint: String,
}

pub fn canonicalize_repo_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let pb = std::fs::canonicalize(trimmed).unwrap_or_else(|_| Path::new(trimmed).to_path_buf());
    let mut s = pb.to_string_lossy().to_string();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        s = stripped.to_string();
    }
    s
}

/// Redacts secrets, tokens, private keys, and `.env` credential assignments before external peer dispatch.
pub fn redact_secrets_in_diff(diff: &str) -> String {
    let patterns = [
        // Multi-line PEM private keys
        r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
        r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----",
        // OpenAI / Anthropic / Stripe / GitHub / Google / AWS / npm / Slack tokens
        r"\bsk-proj-[A-Za-z0-9_\-]{12,}\b",
        r"\bsk-ant-[A-Za-z0-9_\-]{12,}\b",
        r"\bsk-[A-Za-z0-9_\-]{20,}\b",
        r"(?i)\b(?:sk|rk|pk)_(?:live|test)_[A-Za-z0-9]{12,}\b",
        r"\bgithub_pat_[A-Za-z0-9_]{16,}\b",
        r"\bgh[pousr]_[A-Za-z0-9_]{16,}\b",
        r"\bAIza[0-9A-Za-z\-_]{20,}\b",
        r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
        r"\bnpm_[A-Za-z0-9]{16,}\b",
        r"\bxox[baprs]-[A-Za-z0-9\-]{10,}\b",
        r"(?i)\bBearer\s+[A-Za-z0-9\-._~+/]+=*",
    ];
    let mut out = diff.to_string();
    for pat in patterns {
        if let Ok(re) = Regex::new(pat) {
            out = re.replace_all(&out, "[REDACTED_SECRET]").into_owned();
        }
    }
    // Redact .env / config secret key=value assignments while preserving key names
    if let Ok(env_re) = Regex::new(
        r#"(?im)^([+\-\s]*(?:export\s+)?[A-Z0-9_]*(?:SECRET|TOKEN|PASSWORD|PASSWD|PRIVATE_KEY|API_KEY|ACCESS_KEY|AUTH_KEY|SIGNING_KEY)[A-Z0-9_]*\s*[:=]\s*["']?)([^\s"'#]{6,})(["']?)"#,
    ) {
        out = env_re
            .replace_all(&out, "${1}[REDACTED_SECRET]${3}")
            .into_owned();
    }
    out
}

/// Returns true if high-risk secret markers still appear present even after redaction (fail-closed guard).
fn has_unresolved_secret_marker(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("begin rsa private key")
        || lower.contains("begin openssh private key")
        || lower.contains("begin ec private key")
        || lower.contains("begin private key")
}

fn sha256_short(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    digest
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
}

fn run_git_checked(repo_path: &str, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_path)
        .args(args)
        .output()
        .map_err(|e| anyhow!("Falha ao executar git em `{repo_path}`: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(anyhow!(
            "git {} falhou em `{repo_path}`: {}",
            args.join(" "),
            if stderr.is_empty() { "exit != 0".to_string() } else { stderr }
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn parse_numstat(numstat: &str) -> (i64, i64, i64, Vec<String>) {
    let mut files = Vec::new();
    let mut added = 0i64;
    let mut removed = 0i64;
    for line in numstat.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 3 {
            continue;
        }
        added += parts[0].trim().parse::<i64>().unwrap_or(0);
        removed += parts[1].trim().parse::<i64>().unwrap_or(0);
        let path = parts[2..].join("\t").trim().to_string();
        if !path.is_empty() && !files.contains(&path) {
            files.push(path);
        }
    }
    (files.len() as i64, added, removed, files)
}

fn extract_diff(
    db: &Db,
    repo_path: &str,
    work_order_id: Option<&str>,
) -> Result<ExtractedDiff> {
    let canonical_repo = canonicalize_repo_path(repo_path);

    if let Some(wo_id) = work_order_id {
        let wo = db
            .get_work_order(wo_id)?
            .ok_or_else(|| anyhow!("Work Order `{wo_id}` não encontrado."))?;
        let d = wo.git_diff.unwrap_or_default();
        if d.trim().is_empty() {
            return Err(anyhow!(
                "Work Order `{wo_id}` não possui diff gravado para revisão — nada pode ser aprovado."
            ));
        }
        let (fc, add, rem, files) = parse_diff_metrics(&d);
        let fp = sha256_short(&format!("{}\n{}", wo.id, d));
        return Ok(ExtractedDiff {
            source_kind: "work_order".to_string(),
            source_ref: format!("wo:{}:{}", wo.id, &fp[..10]),
            canonical_repo: canonicalize_repo_path(&wo.repo_path),
            diff_text: d,
            stat_text: wo.title,
            files_changed: fc,
            lines_added: add,
            lines_removed: rem,
            changed_files: files,
            untracked_files: vec![],
            fingerprint: fp,
        });
    }

    let root = Path::new(&canonical_repo);
    if canonical_repo.is_empty() || !root.is_dir() {
        return Err(anyhow!("Repositório não encontrado: {repo_path}"));
    }

    // H1: Verify valid Git repository explicitly (NEVER fall back to empty diff -> fake "safe"!)
    let inside = run_git_checked(&canonical_repo, &["rev-parse", "--is-inside-work-tree"])?;
    if inside.trim() != "true" {
        return Err(anyhow!(
            "Diretório `{canonical_repo}` não é uma worktree Git válida."
        ));
    }

    let has_head = Command::new("git")
        .args(["-C", &canonical_repo, "rev-parse", "--verify", "HEAD"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    let (stat_tracked, numstat_raw, mut diff) = if has_head {
        let st = run_git_checked(&canonical_repo, &["diff", "--stat", "HEAD"])?;
        let ns = run_git_checked(&canonical_repo, &["diff", "--numstat", "HEAD"])?;
        let df = run_git_checked(&canonical_repo, &["diff", "HEAD"])?;
        (st, ns, df)
    } else {
        // Unborn HEAD (brand-new repo with 0 commits): inspect staged diff cleanly
        let st = run_git_checked(&canonical_repo, &["diff", "--cached", "--stat"])?;
        let ns = run_git_checked(&canonical_repo, &["diff", "--cached", "--numstat"])?;
        let df = run_git_checked(&canonical_repo, &["diff", "--cached"])?;
        (st, ns, df)
    };

    // H1: Discover untracked non-ignored files so repos with only new files are NEVER rubber-stamped "safe"
    let porcelain = run_git_checked(&canonical_repo, &["status", "--porcelain=v1", "-uall"])?;
    let mut untracked_files: Vec<String> = Vec::new();
    for line in porcelain.lines() {
        if let Some(rest) = line.strip_prefix("?? ") {
            let p = rest.trim().trim_matches('"').to_string();
            if !p.is_empty() {
                untracked_files.push(p);
            }
        }
    }

    let (mut files_changed, mut lines_added, lines_removed, mut changed_files) =
        parse_numstat(&numstat_raw);
    if files_changed == 0 && !diff.trim().is_empty() {
        let fallback = parse_diff_metrics(&diff);
        files_changed = fallback.0;
        lines_added = fallback.1;
        changed_files = fallback.3;
    }

    let mut stat = stat_tracked;
    if !untracked_files.is_empty() {
        stat.push_str(&format!(
            "\nArquivos novos (untracked, {}): {}",
            untracked_files.len(),
            untracked_files
                .iter()
                .take(12)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
        for uf in untracked_files.iter().take(UNTRACKED_PREVIEW_MAX_FILES) {
            if !changed_files.contains(uf) {
                changed_files.push(uf.clone());
                files_changed += 1;
            }
            let full_path = root.join(uf);
            if let Ok(bytes) = std::fs::read(&full_path) {
                // Skip obvious binaries (NUL bytes)
                if !bytes.iter().take(1024).any(|b| *b == 0) {
                    let preview_raw = String::from_utf8_lossy(
                        &bytes[..bytes.len().min(UNTRACKED_PREVIEW_MAX_BYTES)],
                    );
                    let added_lines = preview_raw.lines().count() as i64;
                    lines_added += added_lines;
                    diff.push_str(&format!("\ndiff --git a/{uf} b/{uf}\nnew file (untracked)\n+++ b/{uf}\n"));
                    for l in preview_raw.lines() {
                        diff.push('+');
                        diff.push_str(l);
                        diff.push('\n');
                    }
                    if bytes.len() > UNTRACKED_PREVIEW_MAX_BYTES {
                        diff.push_str(&format!("+[TRUNCATED untracked file: {} bytes total]\n", bytes.len()));
                    }
                } else {
                    diff.push_str(&format!("\ndiff --git a/{uf} b/{uf}\nBinary untracked file ({} bytes)\n", bytes.len()));
                }
            }
        }
        // Account for any remaining untracked files beyond preview cap
        for uf in untracked_files.iter().skip(UNTRACKED_PREVIEW_MAX_FILES) {
            if !changed_files.contains(uf) {
                changed_files.push(uf.clone());
                files_changed += 1;
            }
        }
    }

    let fp = sha256_short(&format!("{canonical_repo}\n{stat}\n{diff}"));
    Ok(ExtractedDiff {
        source_kind: "git_diff".to_string(),
        source_ref: format!("diff:{}", &fp[..12]),
        canonical_repo,
        diff_text: diff,
        stat_text: stat,
        files_changed,
        lines_added,
        lines_removed,
        changed_files,
        untracked_files,
        fingerprint: fp,
    })
}

fn compute_diff_coverage(redacted_diff: &str, total_files: usize) -> (String, u8, usize) {
    let total_chars = redacted_diff.chars().count();
    if total_chars == 0 {
        return (String::new(), 100, total_files);
    }
    let clip: String = redacted_diff.chars().take(REVIEW_DIFF_CLIP_CHARS).collect();
    let sent_chars = clip.chars().count();
    let coverage_pct = if sent_chars >= total_chars {
        100u8
    } else {
        (((sent_chars as f64 / total_chars as f64) * 100.0).floor() as u8).clamp(1, 99)
    };
    let mut covered_files = BTreeSet::new();
    for line in clip.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(b_part) = rest.split(" b/").nth(1) {
                covered_files.insert(b_part.trim().to_string());
            }
        } else if let Some(rest) = line.strip_prefix("+++ b/") {
            covered_files.insert(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("--- a/") {
            if !rest.trim().is_empty() && rest.trim() != "/dev/null" {
                covered_files.insert(rest.trim().to_string());
            }
        }
    }
    let files_covered = if total_files == 0 {
        0
    } else if coverage_pct == 100 {
        total_files
    } else {
        covered_files.len().min(total_files)
    };
    (clip, coverage_pct, files_covered)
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
    safe_project: &str,
    safe_stat: &str,
    diff_clip: &str,
    coverage_pct: u8,
    files_covered: usize,
    files_total: usize,
    static_risks: &[String],
) -> PeerReviewVote {
    let started = std::time::Instant::now();
    let coverage_note = if coverage_pct < 100 {
        format!(
            "ATENÇÃO: este trecho cobre apenas {coverage_pct}% do diff ({files_covered}/{files_total} arquivos). NÃO afirme que todos os arquivos foram revisados."
        )
    } else {
        format!("Cobertura completa: 100% do diff ({files_total} arquivo(s)).")
    };
    let prompt = format!(
        r#"Você é um Revisor Adversarial Independente (SOMENTE LEITURA, isolado sem ferramentas) no Conselho Equinox.
Analise este diff buscando bugs reais, regressões, conflitos semânticos, vazamentos ou falhas de segurança.
Responda ESTRITAMENTE em JSON válido em português do Brasil:
{{"verdict":"safe|check|blocker","headline":"1 frase humana clara (<= 85 chars)","changes":["bullet curto 1","bullet curto 2"],"risks":["risco concreto com arquivo/motivo — ou [] se seguro"]}}

Projeto: {safe_project}
{coverage_note}
Resumo stat (segredos redatados):
{safe_stat}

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
        providers::run_readonly_review_cli(cfg, reviewer, &prompt, None, 75).await
    };

    let duration_ms = started.elapsed().as_millis() as i64;

    match ai_res {
        Err(err) => {
            let mut risks = static_risks.to_vec();
            risks.push(format!(
                "Revisor `{reviewer}` não respondeu ({}). Revise manualmente antes de commitar.",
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
                    .unwrap_or_else(|| format!("Parecer de {reviewer} sobre {safe_project}"));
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

/// Computes strict council consensus:
/// - Requires >= 2 DISTINCT completed `safe` votes AND 100% diff coverage for `unanimous_pass` (`safe`).
/// - Partial coverage (<100%), single-reviewer pass, disagreement, or incomplete votes NEVER emit green `safe`!
pub fn synthesize_council_consensus(
    votes: &[PeerReviewVote],
    coverage_pct: u8,
) -> (&'static str, &'static str, Option<String>) {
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

    let distinct_safe_reviewers: BTreeSet<&str> = safes.iter().map(|v| v.reviewer.as_str()).collect();
    if coverage_pct < 100 {
        return (
            "partial_pass",
            "check",
            Some(format!(
                "Cobertura parcial ({coverage_pct}% do diff) — o restante não foi lido e precisa de conferência."
            )),
        );
    }
    if distinct_safe_reviewers.len() < 2 {
        return (
            "single_pass",
            "check",
            Some("Aprovado por apenas 1 revisor — requer 2º revisor independente para consenso unânime.".to_string()),
        );
    }

    ("unanimous_pass", "safe", None)
}

/// Generates a human-digestible 3-bullet Executive Review Card ("Driver -> Isolated Read-Only Reviewer").
/// Fails closed on git errors, partial coverage, malformed output, or unresolved secrets.
pub async fn generate_review_card(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    req: GenerateReviewReq,
) -> Result<ReviewCard> {
    let extracted = extract_diff(db, &req.repo_path, req.work_order_id.as_deref())?;
    let project = resolve_project_name(req.project.as_deref(), &extracted.canonical_repo);
    let mut reviewer = req
        .reviewer_engine
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| matches!(s.as_str(), "local" | "codex" | "claude"))
        .unwrap_or_else(|| "local".to_string());

    let mut static_risks = static_risk_scan(&extracted.diff_text);
    let redacted_diff = redact_secrets_in_diff(&extracted.diff_text);
    let redacted_stat = redact_secrets_in_diff(&extracted.stat_text);
    let safe_project = redact_secrets_in_diff(&project);
    if has_unresolved_secret_marker(&redacted_diff) || has_unresolved_secret_marker(&redacted_stat) {
        reviewer = "local".to_string();
        static_risks.push("Material sensível de chave privada detectado — envio externo bloqueado (mantido só na GPU local).".into());
    }

    let (diff_clip, coverage_pct, files_covered) =
        compute_diff_coverage(&redacted_diff, extracted.files_changed.max(0) as usize);

    let (verdict, headline_pt, changes_pt, risks_pt) = if extracted.diff_text.trim().is_empty()
        && extracted.untracked_files.is_empty()
    {
        (
            "safe".to_string(),
            format!("Sem alterações pendentes no git de {safe_project}."),
            vec![],
            vec![],
        )
    } else {
        let vote = run_single_peer_vote(
            cfg,
            engine,
            &reviewer,
            &safe_project,
            &redacted_stat,
            &diff_clip,
            coverage_pct,
            files_covered,
            extracted.files_changed.max(0) as usize,
            &static_risks,
        )
        .await;
        let mut card_verdict = if vote.verdict == "incomplete" {
            "check".to_string()
        } else {
            vote.verdict
        };
        let mut risks = vote.risks_pt;
        let mut headline = vote.headline_pt;
        if coverage_pct < 100 && card_verdict == "safe" {
            card_verdict = "check".to_string();
            headline = format!(
                "Cobertura parcial ({coverage_pct}% · {files_covered}/{} arq.) em {safe_project}",
                extracted.files_changed
            );
            risks.push(format!(
                "Apenas {coverage_pct}% do diff coube no contexto ({files_covered}/{} arquivos).",
                extracted.files_changed
            ));
        }
        let changes = if vote.changes_pt.is_empty() {
            extracted
                .changed_files
                .iter()
                .take(3)
                .map(|f| format!("Alterado `{f}`"))
                .collect()
        } else {
            vote.changes_pt
        };
        (card_verdict, headline, changes, risks)
    };

    let card = ReviewCard {
        id: format!("rev_{}", &Uuid::new_v4().simple().to_string()[..10]),
        project: safe_project.clone(),
        repo_path: extracted.canonical_repo,
        source_kind: extracted.source_kind,
        source_ref: extracted.source_ref,
        reviewer_engine: reviewer,
        verdict,
        headline_pt,
        changes_pt,
        risks_pt,
        files_changed: extracted.files_changed,
        lines_added: extracted.lines_added,
        lines_removed: extracted.lines_removed,
        approved: false,
        created_at: Utc::now().to_rfc3339(),
    };
    db.insert_review_card(&card)?;
    warm_cache::evict_prefix("agora");
    let _ = tx.send(json!({"type": "review_updated", "data": {"id": card.id, "project": safe_project}}).to_string());
    Ok(card)
}

/// Strictly selects up to 2 DISTINCT independent reviewers, NEVER including `author_provider`.
fn select_independent_reviewers(
    cfg: &EquinoxConfig,
    requested: &[String],
    author_provider: Option<&str>,
    local_only: bool,
) -> Vec<String> {
    if local_only {
        return vec!["local".to_string()];
    }
    let author = author_provider
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let mut selected: Vec<String> = Vec::new();
    let candidates: Vec<String> = if !requested.is_empty() {
        requested
            .iter()
            .map(|r| r.trim().to_ascii_lowercase())
            .filter(|r| matches!(r.as_str(), "claude" | "codex" | "local"))
            .collect()
    } else {
        providers::available_review_peers(cfg, author_provider)
    };

    for cand in candidates {
        if cand == author || (author == "antigravity" && cand == "gemini") {
            continue;
        }
        if !selected.contains(&cand) {
            selected.push(cand);
        }
        if selected.len() >= 2 {
            break;
        }
    }
    if selected.is_empty() {
        selected.push("local".to_string());
    } else if selected.len() == 1 && selected[0] != "local" {
        selected.push("local".to_string());
    }
    selected
}

/// Proactive Cross-Provider Adversarial Council Review:
/// - Verified isolated tool-disabled peer CLIs in empty sandbox dirs (NEVER mutating user repo)
/// - Deduplicates identical `(canonical_repo, diff_fingerprint, reviewers)` within 10 minutes
/// - Enforces secret redaction & local-only fallback on unresolved private-key material
/// - Requires >=2 distinct completed safe votes AND 100% diff coverage for `unanimous_pass`
pub async fn generate_adversarial_council_review(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    req: CouncilReviewReq,
) -> Result<CouncilReviewResult> {
    let extracted = extract_diff(db, &req.repo_path, req.work_order_id.as_deref())?;
    let project = resolve_project_name(req.project.as_deref(), &extracted.canonical_repo);
    let mut static_risks = static_risk_scan(&extracted.diff_text);

    let redacted_diff = redact_secrets_in_diff(&extracted.diff_text);
    let redacted_stat = redact_secrets_in_diff(&extracted.stat_text);
    let safe_project = redact_secrets_in_diff(&project);

    let unresolved_secret =
        has_unresolved_secret_marker(&redacted_diff) || has_unresolved_secret_marker(&redacted_stat);
    let force_local_only = req.local_only || unresolved_secret;
    if unresolved_secret {
        static_risks.push(
            "Material sensível de chave privada detectado — envio externo bloqueado (mantido só na GPU local)."
                .into(),
        );
    }

    let selected = select_independent_reviewers(
        cfg,
        &req.reviewers,
        req.author_provider.as_deref(),
        force_local_only,
    );
    let reviewer_label = format!("council:{}", selected.join("+"));
    let (diff_clip, coverage_pct, files_covered) =
        compute_diff_coverage(&redacted_diff, extracted.files_changed.max(0) as usize);

    // H4: Idempotent deduplication within 10 minutes for identical (canonical_repo, source_ref, reviewer_label)
    let cutoff_10m = Utc::now() - Duration::minutes(10);
    if let Ok(recent) = db.list_review_cards(None, 40) {
        if let Some(existing) = recent.into_iter().find(|c| {
            canonicalize_repo_path(&c.repo_path).eq_ignore_ascii_case(&extracted.canonical_repo)
                && c.source_ref == extracted.source_ref
                && c.reviewer_engine == reviewer_label
                && DateTime::parse_from_rfc3339(&c.created_at)
                    .map(|dt| dt.with_timezone(&Utc) >= cutoff_10m)
                    .unwrap_or(false)
        }) {
            let consensus = if existing.verdict == "blocker" {
                "blocker"
            } else if existing.verdict == "safe" {
                "unanimous_pass"
            } else if coverage_pct < 100 {
                "partial_pass"
            } else {
                "disagreement"
            };
            return Ok(CouncilReviewResult {
                consensus: consensus.to_string(),
                disagreement_pt: if consensus == "unanimous_pass" {
                    None
                } else {
                    Some(existing.headline_pt.clone())
                },
                card: existing,
                votes: vec![],
                notified_author: false,
                coverage_pct,
                files_covered,
                files_total: extracted.files_changed.max(0) as usize,
                untracked_files: extracted.untracked_files,
                diff_fingerprint: extracted.fingerprint,
                deduplicated: true,
            });
        }
    }

    let nothing_to_review =
        extracted.diff_text.trim().is_empty() && extracted.untracked_files.is_empty();

    let votes: Vec<PeerReviewVote> = if nothing_to_review {
        vec![PeerReviewVote {
            reviewer: "git".to_string(),
            verdict: "safe".to_string(),
            headline_pt: format!("Árvore Git limpa — sem alterações pendentes em {safe_project}."),
            changes_pt: vec![],
            risks_pt: vec![],
            duration_ms: 0,
            error: None,
        }]
    } else {
        let futs = selected.iter().map(|rev| {
            run_single_peer_vote(
                cfg,
                engine,
                rev,
                &safe_project,
                &redacted_stat,
                &diff_clip,
                coverage_pct,
                files_covered,
                extracted.files_changed.max(0) as usize,
                &static_risks,
            )
        });
        futures_util::future::join_all(futs).await
    };

    let (consensus, card_verdict, disagreement_pt) = if nothing_to_review {
        ("clean_tree", "safe", None)
    } else {
        synthesize_council_consensus(&votes, coverage_pct)
    };

    let headline_pt = disagreement_pt.clone().unwrap_or_else(|| {
        if nothing_to_review {
            format!("Árvore Git limpa · sem alterações pendentes em {safe_project}.")
        } else {
            format!(
                "Consenso unânime ({}) · {}/{} arq. (100%) em {safe_project}.",
                selected.join(" + "),
                files_covered,
                extracted.files_changed
            )
        }
    });

    let mut changes_pt: Vec<String> = Vec::new();
    let mut risks_pt: Vec<String> = Vec::new();
    if coverage_pct < 100 {
        risks_pt.push(format!(
            "Cobertura parcial: {coverage_pct}% do diff ({files_covered}/{} arquivos) foi lido pelos revisores.",
            extracted.files_changed
        ));
    }
    if !extracted.untracked_files.is_empty() {
        changes_pt.push(format!(
            "{} arquivo(s) novo(s) ainda não rastreados (untracked): {}",
            extracted.untracked_files.len(),
            extracted
                .untracked_files
                .iter()
                .take(4)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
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
        changes_pt = extracted
            .changed_files
            .iter()
            .take(3)
            .map(|f| format!("Alterado `{f}`"))
            .collect();
    }

    let card = ReviewCard {
        id: format!("rev_{}", &Uuid::new_v4().simple().to_string()[..10]),
        project: safe_project.clone(),
        repo_path: extracted.canonical_repo,
        source_kind: format!("council_{}", extracted.source_kind),
        source_ref: extracted.source_ref,
        reviewer_engine: reviewer_label,
        verdict: card_verdict.to_string(),
        headline_pt,
        changes_pt: changes_pt.into_iter().take(6).collect(),
        risks_pt: risks_pt.clone().into_iter().take(6).collect(),
        files_changed: extracted.files_changed,
        lines_added: extracted.lines_added,
        lines_removed: extracted.lines_removed,
        approved: false,
        created_at: Utc::now().to_rfc3339(),
    };
    db.insert_review_card(&card)?;
    warm_cache::evict_prefix("agora");

    // Proactive peer feedback: notify author_provider via Equinox Inbox if Council flagged risks/disagreements
    let mut notified_author = false;
    if req.notify_author && !matches!(consensus, "unanimous_pass" | "clean_tree") {
        if let Some(author) = req.author_provider.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let body = format!(
                "Conselho Adversarial ({}) revisou `{safe_project}` (ref: `{}` · cobertura {}% · consenso: `{consensus}`).\n{}\nRiscos:\n{}",
                selected.join(" + "),
                card.source_ref,
                coverage_pct,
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
                project: safe_project.clone(),
                subject: format!("[Conselho Adversarial] {safe_project}: {consensus}"),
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
            "data": {"id": card.id, "project": safe_project, "consensus": consensus}
        })
        .to_string(),
    );

    Ok(CouncilReviewResult {
        consensus: consensus.to_string(),
        disagreement_pt,
        card,
        votes,
        notified_author,
        coverage_pct,
        files_covered,
        files_total: extracted.files_changed.max(0) as usize,
        untracked_files: extracted.untracked_files,
        diff_fingerprint: extracted.fingerprint,
        deduplicated: false,
    })
}

/// Closed-loop action from UI: sends a structured fix request based on an existing ReviewCard directly to `to_provider`.
pub fn request_fix_from_review_card(
    db: &Db,
    tx: &broadcast::Sender<String>,
    review_id: &str,
    to_provider: &str,
    extra_note: Option<&str>,
) -> Result<AgentMessage> {
    let target = to_provider.trim().to_ascii_lowercase();
    if !matches!(target.as_str(), "claude" | "codex" | "gemini" | "local") {
        return Err(anyhow!("Provedor destino inválido: `{to_provider}`"));
    }
    let card = db
        .list_review_cards(None, 200)?
        .into_iter()
        .find(|c| c.id == review_id)
        .ok_or_else(|| anyhow!("Cartão de revisão `{review_id}` não encontrado."))?;

    let mut body = format!(
        "Correção solicitada pelo usuário com base na revisão `{}` ({}) de `{}` ({}):\nResumo: {}\n",
        card.id, card.reviewer_engine, card.project, card.source_ref, card.headline_pt
    );
    if !card.risks_pt.is_empty() {
        body.push_str("\nRiscos apontados:\n");
        for r in &card.risks_pt {
            body.push_str(&format!("- {r}\n"));
        }
    }
    if let Some(note) = extra_note.map(str::trim).filter(|s| !s.is_empty()) {
        body.push_str(&format!("\nNota do usuário: {note}\n"));
    }
    let msg = AgentMessage {
        id: format!("msg_{}", &Uuid::new_v4().simple().to_string()[..10]),
        from_provider: "user_council".to_string(),
        to_provider: target,
        project: card.project.clone(),
        subject: format!("[Corrigir] {} ({})", card.project, card.verdict),
        body,
        thread_id: format!("thr_{}", &Uuid::new_v4().simple().to_string()[..8]),
        status: "unread".to_string(),
        created_at: Utc::now().to_rfc3339(),
    };
    db.insert_agent_message(&msg)?;
    warm_cache::evict_prefix("agora");
    let _ = tx.send(json!({"type": "message_updated", "data": {"id": msg.id}}).to_string());
    Ok(msg)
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
        } else if let Some(rest) = line.strip_prefix("--- a/") {
            let f = rest.trim().to_string();
            if !f.is_empty() && f != "/dev/null" && !files.contains(&f) {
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
        if (lower.contains("api_key = \"")
            || lower.contains("sk_live_")
            || lower.contains("sk-proj-")
            || lower.contains("sk-ant-")
            || lower.contains("github_pat_")
            || lower.contains("akia")
            || lower.contains("begin private key"))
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
    fn redacts_modern_provider_tokens_private_keys_and_env_values() {
        let dirty = concat!(
            "+const a = 'sk-proj-AbCdEfGhIjKlMnOpQrStUv1234';\n",
            "+const b = 'github_pat_11ABCDEFG_0123456789abcdef';\n",
            "+const c = 'AKIAIOSFODNN7EXAMPLE';\n",
            "+const d = 'npm_abcdefghijklmnopqrstuvwxyz1234';\n",
            "+STRIPE_SECRET_KEY=whsec_supersecretvalue123\n",
            "+-----BEGIN PRIVATE KEY-----\n+MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcw\n+-----END PRIVATE KEY-----\n",
        );
        let clean = redact_secrets_in_diff(dirty);
        assert!(!clean.contains("sk-proj-"));
        assert!(!clean.contains("github_pat_"));
        assert!(!clean.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(!clean.contains("npm_abc"));
        assert!(!clean.contains("whsec_supersecretvalue123"));
        assert!(!clean.contains("MIIEvQIBADAN"));
        assert!(clean.contains("[REDACTED_SECRET]"));
    }

    #[test]
    fn consensus_requires_two_distinct_reviewers_and_full_coverage_for_unanimous_pass() {
        let one_safe = vec![PeerReviewVote {
            reviewer: "codex".into(),
            verdict: "safe".into(),
            headline_pt: "ok".into(),
            changes_pt: vec![],
            risks_pt: vec![],
            duration_ms: 10,
            error: None,
        }];
        let (c1, v1, _) = synthesize_council_consensus(&one_safe, 100);
        assert_eq!(c1, "single_pass");
        assert_eq!(v1, "check");

        let two_safe = vec![
            one_safe[0].clone(),
            PeerReviewVote {
                reviewer: "claude".into(),
                verdict: "safe".into(),
                headline_pt: "ok".into(),
                changes_pt: vec![],
                risks_pt: vec![],
                duration_ms: 12,
                error: None,
            },
        ];
        // Partial coverage MUST NOT emit unanimous_pass!
        let (c_partial, v_partial, _) = synthesize_council_consensus(&two_safe, 42);
        assert_eq!(c_partial, "partial_pass");
        assert_eq!(v_partial, "check");

        // Full coverage + 2 distinct independent safe votes => unanimous_pass!
        let (c_full, v_full, _) = synthesize_council_consensus(&two_safe, 100);
        assert_eq!(c_full, "unanimous_pass");
        assert_eq!(v_full, "safe");
    }

    #[test]
    fn non_git_directory_fails_closed_instead_of_returning_safe() {
        let tmp = std::env::temp_dir().join(format!("eq_nongit_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        let db = Db::open(&tmp.join("t.db")).unwrap();
        let res = extract_diff(&db, tmp.to_str().unwrap(), None);
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(res.is_err());
    }

    #[test]
    fn reviewer_selection_excludes_author_and_deduplicates() {
        let cfg = EquinoxConfig::default();
        let picked = select_independent_reviewers(
            &cfg,
            &["claude".into(), "claude".into(), "codex".into()],
            Some("claude"),
            false,
        );
        assert!(!picked.contains(&"claude".to_string()));
        assert_eq!(picked, vec!["codex".to_string(), "local".to_string()]);
    }
}
