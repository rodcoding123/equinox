use crate::config::EquinoxConfig;
use crate::db::{AutoResearchRunRow, Db, KaizenExperiment};
use crate::insights;
use crate::llm::LocalEngineManager;
use crate::setup;
use anyhow::{Result, anyhow};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tokio::sync::broadcast;
use uuid::Uuid;
use walkdir::WalkDir;

static AUTORESEARCH_RUNNING: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KaizenWeekPoint {
    pub week_label: String,
    pub tasks: u64,
    pub billable_tokens: u64,
    pub avg_tokens_per_task: u64,
    pub tokens_saved: u64,
    pub avg_quality: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KaizenDashboard {
    pub updated_at: String,
    pub efficiency_streak_label: String,
    pub weekly_trend: Vec<KaizenWeekPoint>,
    pub experiments: Vec<KaizenExperiment>,
    pub validated_count: usize,
    pub active_count: usize,
    pub regressed_count: usize,
    pub latest_autoresearch: Option<AutoResearchResult>,
    pub autoresearch_history: Vec<AutoResearchRunRow>,
    pub cli_filter_commands_7d: i64,
    pub cli_filter_tokens_saved_7d: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateExperimentReq {
    pub title: String,
    pub kind: Option<String>,
    pub hypothesis: String,
    pub rule_content: Option<String>,
    pub rule_scope: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DistilledProposal {
    pub title: String,
    pub scope: String,
    pub kind: String, // "rule_ssot" | "skill"
    pub rule_text: String,
    pub evidence_count: usize,
    pub sample_quotes: Vec<String>,
    pub rationale: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DistillCorrectionsResponse {
    pub scanned_sessions: usize,
    pub corrections_found: usize,
    pub generated_by_model: String,
    pub proposals: Vec<DistilledProposal>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrainHygieneResult {
    pub total_memories_before: usize,
    pub duplicates_removed: usize,
    pub stale_archived: usize,
    pub total_memories_after: usize,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoResearchModelScore {
    pub model: String,
    #[serde(default)]
    pub backend: String,
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub placement: crate::config::ModelPlacement,
    pub overall_score: f64,
    pub accuracy_pct: f64,
    pub zero_refusal_pct: f64,
    pub avg_latency_ms: u64,
    pub est_tok_per_sec: f64,
    pub vram_clean: bool,
    pub tasks_passed: usize,
    pub tasks_total: usize,
    pub notes: String,
}

/// P3 + M-09 Placement-Aware Shootout Scoring:
/// Replaces the old raw `+15 pts` VRAM-only penalty with verified accuracy (60%), zero-refusal
/// reliability (20%), continuous throughput (15%), and modest placement headroom (5%).
/// A candidate with `passed == 0` ALWAYS scores `0.0` (cannot earn placement/speed points or win!).
pub fn compute_shootout_score(
    passed: usize,
    refusals: usize,
    total: usize,
    total_ms: u64,
    total_out_tok: i64,
    placement: crate::config::ModelPlacement,
) -> (f64, f64, f64, f64) {
    let n = total.max(1);
    let acc = (passed as f64 / n as f64) * 100.0;
    let zero_ref = ((n.saturating_sub(refusals)) as f64 / n as f64) * 100.0;
    let tok_s = if total_ms > 0 {
        ((total_out_tok as f64 / (total_ms as f64 / 1000.0)) * 10.0).round() / 10.0
    } else {
        0.0
    };
    if passed == 0 {
        return (0.0, 0.0, (zero_ref * 10.0).round() / 10.0, tok_s);
    }
    let speed_pts = (tok_s.min(60.0) / 60.0) * 15.0;
    let placement_pts = match placement {
        crate::config::ModelPlacement::VramOnly => 5.0,
        crate::config::ModelPlacement::VramRam => 3.0,
        crate::config::ModelPlacement::VramRamNvme => 1.5,
        crate::config::ModelPlacement::Unknown => 0.0,
    };
    let overall = ((acc * 0.60) + (zero_ref * 0.20) + speed_pts + placement_pts).clamp(0.0, 100.0);
    (
        (overall * 10.0).round() / 10.0,
        (acc * 10.0).round() / 10.0,
        (zero_ref * 10.0).round() / 10.0,
        tok_s,
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoResearchResult {
    pub id: String,
    pub trigger_source: String,
    pub created_at: String,
    pub tasks_count: usize,
    pub winner_model: String,
    /// M-10: Structured backend & endpoint identity of the winner so activation NEVER drops into Ollama blindly!
    #[serde(default)]
    pub winner_backend: Option<String>,
    #[serde(default)]
    pub winner_endpoint: Option<String>,
    pub summary_pt: String,
    pub models: Vec<AutoResearchModelScore>,
}

// ============================================================================
// 1. KAIZEN PDCA DASHBOARD & EXPERIMENTS (PLAN -> DO -> CHECK -> ACT)
// ============================================================================

pub fn compute_kaizen_dashboard(db: &Db) -> KaizenDashboard {
    let bm30 = insights::compute_benchmark_report(db, 30, None);
    let _ = evaluate_all_experiments_with_report(db, &bm30);
    let experiments = db.list_kaizen_experiments(30).unwrap_or_default();

    let validated_count = experiments.iter().filter(|e| e.status == "validated").count();
    let active_count = experiments.iter().filter(|e| e.status == "active").count();
    let regressed_count = experiments.iter().filter(|e| e.status == "regressed").count();

    // Group daily_series into 4 chronological weekly buckets (oldest -> newest)
    let mut weekly_trend = Vec::new();
    let ds = &bm30.daily_series;
    if !ds.is_empty() {
        let chunks: Vec<&[insights::DailyTrendPoint]> = ds.chunks(7).collect();
        let start = chunks.len().saturating_sub(4);
        let slice = &chunks[start..];
        let n = slice.len();
        for (idx, chunk) in slice.iter().enumerate() {
            let tasks: u64 = chunk.iter().map(|d| d.tasks_count).sum();
            let billable: u64 = chunk
                .iter()
                .map(|d| d.claude_tokens + d.codex_tokens + d.gemini_tokens)
                .sum();
            let saved: u64 = chunk.iter().map(|d| d.saved_tokens).sum();
            let q_sum: f64 = chunk.iter().map(|d| d.avg_quality * (d.tasks_count.max(1) as f64)).sum();
            let q_w: f64 = chunk.iter().map(|d| d.tasks_count.max(1) as f64).sum();
            let label = if idx + 1 == n {
                "Esta semana".to_string()
            } else {
                format!("Sem -{}", n - 1 - idx)
            };
            weekly_trend.push(KaizenWeekPoint {
                week_label: label,
                tasks,
                billable_tokens: billable,
                avg_tokens_per_task: if tasks > 0 { billable / tasks } else { 0 },
                tokens_saved: saved,
                avg_quality: if q_w > 0.0 { (q_sum / q_w * 10.0).round() / 10.0 } else { 0.0 },
            });
        }
    }

    let efficiency_streak_label = if weekly_trend.len() >= 2 {
        let prev = &weekly_trend[weekly_trend.len() - 2];
        let curr = &weekly_trend[weekly_trend.len() - 1];
        if prev.avg_tokens_per_task > 0 && curr.avg_tokens_per_task > 0 {
            let pct = ((curr.avg_tokens_per_task as f64 - prev.avg_tokens_per_task as f64)
                / prev.avg_tokens_per_task as f64)
                * 100.0;
            if pct <= -5.0 {
                format!("Em melhoria: {:.0}% menos tokens/tarefa vs semana anterior", pct.abs())
            } else if pct >= 10.0 {
                format!("Atenção: +{:.0}% tokens/tarefa vs semana anterior", pct)
            } else {
                "Ritmo estável — aplique um experimento Kaizen abaixo para baixar tokens/tarefa".into()
            }
        } else {
            "Coletando histórico semanal para curva Kaizen".into()
        }
    } else {
        "Semana 1 de baseline Kaizen registrada".into()
    };

    let ar_hist = db.list_autoresearch_runs(6).unwrap_or_default();
    let latest_ar = ar_hist.first().and_then(|row| {
        let models: Vec<AutoResearchModelScore> =
            serde_json::from_str(&row.results_json).unwrap_or_default();
        let win_entry = if row.winner_model.trim().is_empty() {
            None
        } else {
            models
                .iter()
                .find(|m| m.tasks_passed > 0 && m.model == row.winner_model)
                .or_else(|| models.iter().find(|m| m.model == row.winner_model))
        };
        let winner_backend = win_entry
            .map(|w| w.backend.trim().to_string())
            .filter(|s| !s.is_empty());
        let winner_endpoint = win_entry
            .map(|w| w.endpoint.trim().to_string())
            .filter(|s| !s.is_empty());
        Some(AutoResearchResult {
            id: row.id.clone(),
            trigger_source: row.trigger_source.clone(),
            created_at: row.created_at.clone(),
            tasks_count: row.tasks_count as usize,
            winner_model: row.winner_model.clone(),
            winner_backend,
            winner_endpoint,
            summary_pt: row.summary_pt.clone(),
            models,
        })
    });

    let (cli_cmds, cli_saved) = db.filter_savings_stats(7).unwrap_or((0, 0));

    KaizenDashboard {
        updated_at: Utc::now().to_rfc3339(),
        efficiency_streak_label,
        weekly_trend,
        experiments,
        validated_count,
        active_count,
        regressed_count,
        latest_autoresearch: latest_ar,
        autoresearch_history: ar_hist,
        cli_filter_commands_7d: cli_cmds,
        cli_filter_tokens_saved_7d: cli_saved,
    }
}

pub fn create_experiment(
    db: &Db,
    tx: &broadcast::Sender<String>,
    req: CreateExperimentReq,
) -> Result<KaizenExperiment> {
    let bm = insights::compute_benchmark_report(db, 7, None);
    create_experiment_with_baseline(
        db,
        tx,
        req,
        bm.summary.avg_tokens_per_task as i64,
        bm.summary.ecosystem_quality_score,
        bm.summary.overall_friction_pct,
    )
}

pub fn create_experiment_with_baseline(
    db: &Db,
    tx: &broadcast::Sender<String>,
    req: CreateExperimentReq,
    baseline_avg_tokens: i64,
    baseline_quality: f64,
    baseline_friction: f64,
) -> Result<KaizenExperiment> {
    if req.title.trim().is_empty() {
        return Err(anyhow!("Título do experimento é obrigatório."));
    }
    let mut linked_rule_id = None;
    if let Some(ref content) = req.rule_content {
        if !content.trim().is_empty() {
            let scope = req.rule_scope.as_deref().unwrap_or("global");
            let rule = db.insert_ssot_rule(&req.title, content, scope, "kaizen")?;
            let _ = setup::sync_ssot_rules_to_providers(db, tx);
            linked_rule_id = Some(rule.id);
        }
    }

    let exp = KaizenExperiment {
        id: format!("kzn_{}", &Uuid::new_v4().simple().to_string()[..10]),
        title: req.title.trim().to_string(),
        kind: req.kind.unwrap_or_else(|| "rule_ssot".into()),
        hypothesis: req.hypothesis.trim().to_string(),
        action_payload_json: json!({
            "rule_scope": req.rule_scope,
            "has_rule": linked_rule_id.is_some()
        })
        .to_string(),
        linked_rule_id,
        status: "active".into(),
        baseline_avg_tokens,
        baseline_quality,
        baseline_friction,
        current_avg_tokens: baseline_avg_tokens,
        current_quality: baseline_quality,
        current_friction: baseline_friction,
        delta_tokens_pct: 0.0,
        delta_quality: 0.0,
        verdict_note: "Baseline capturado — medindo impacto nas próximas sessões (PDCA CHECK).".into(),
        started_at: Utc::now().to_rfc3339(),
        evaluated_at: None,
    };
    db.insert_kaizen_experiment(&exp)?;
    let _ = db.log_event(
        "kaizen",
        "equinox",
        &format!("Experimento Kaizen iniciado: {}", exp.title),
        &exp.hypothesis,
        0,
        0,
    );
    let _ = tx.send(json!({"type": "kaizen_updated", "data": {"id": exp.id}}).to_string());
    Ok(exp)
}

pub fn evaluate_all_experiments(db: &Db) -> Result<Vec<KaizenExperiment>> {
    let bm = insights::compute_benchmark_report(db, 7, None);
    evaluate_all_experiments_with_report(db, &bm)
}

fn evaluate_all_experiments_with_report(
    db: &Db,
    bm: &insights::BenchmarkReport,
) -> Result<Vec<KaizenExperiment>> {
    let now = Utc::now();
    let mut list = db.list_kaizen_experiments(50)?;
    let recent_day_bm = insights::compute_benchmark_report(db, 1, None);

    for exp in &mut list {
        if exp.status == "reverted" {
            continue;
        }
        let started = DateTime::parse_from_rfc3339(&exp.started_at)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or(now);
        let age_hours = (now - started).num_hours();
        // Use 1-day post-metrics if experiment is fresh (<48h), else 7-day rolling
        let probe = if age_hours < 48 && recent_day_bm.summary.total_tasks >= 3 {
            &recent_day_bm.summary
        } else {
            &bm.summary
        };

        exp.current_avg_tokens = probe.avg_tokens_per_task as i64;
        exp.current_quality = probe.ecosystem_quality_score;
        exp.current_friction = probe.overall_friction_pct;

        let delta_tok_pct = if exp.baseline_avg_tokens > 0 {
            (((exp.current_avg_tokens - exp.baseline_avg_tokens) as f64
                / exp.baseline_avg_tokens as f64)
                * 1000.0)
                .round()
                / 10.0
        } else {
            0.0
        };
        let delta_q = ((exp.current_quality - exp.baseline_quality) * 10.0).round() / 10.0;
        exp.delta_tokens_pct = delta_tok_pct;
        exp.delta_quality = delta_q;
        exp.evaluated_at = Some(now.to_rfc3339());

        if age_hours < 2 {
            exp.status = "active".into();
            exp.verdict_note = "Recém-ativado — aguardando novas tarefas para validar delta real.".into();
        } else if delta_tok_pct <= -8.0 || (delta_q >= 2.0 && delta_tok_pct <= 5.0) {
            exp.status = "validated".into();
            exp.verdict_note = format!(
                "VALIDADO: {:.1}% tok/tarefa e {:+.1} pts de qualidade vs baseline. Recomenda-se manter permanente!",
                delta_tok_pct, delta_q
            );
        } else if delta_tok_pct >= 18.0 || delta_q <= -5.0 {
            exp.status = "regressed".into();
            exp.verdict_note = format!(
                "REGRESSÃO DETECTADA: {:+.1}% tok/tarefa e {:+.1} pts qualidade. Considere reverter em 1 clique.",
                delta_tok_pct, delta_q
            );
        } else {
            exp.status = "active".into();
            exp.verdict_note = format!(
                "Em observação ({}h): {:+.1}% tok/tarefa, {:+.1} pts qualidade.",
                age_hours, delta_tok_pct, delta_q
            );
        }
        let _ = db.update_kaizen_experiment(exp);
    }
    Ok(list)
}

pub fn revert_experiment(
    db: &Db,
    tx: &broadcast::Sender<String>,
    id: &str,
) -> Result<KaizenExperiment> {
    let mut exp = db
        .get_kaizen_experiment(id)?
        .ok_or_else(|| anyhow!("Experimento Kaizen `{id}` não encontrado."))?;
    if let Some(ref rid) = exp.linked_rule_id {
        let _ = db.toggle_ssot_rule(rid, false);
        let _ = setup::sync_ssot_rules_to_providers(db, tx);
    }
    exp.status = "reverted".into();
    exp.verdict_note = "Revertido em 1 clique (regra SSOT associada pausada nas 3 IAs).".into();
    exp.evaluated_at = Some(Utc::now().to_rfc3339());
    db.update_kaizen_experiment(&exp)?;
    let _ = tx.send(json!({"type": "kaizen_updated", "data": {"id": exp.id, "reverted": true}}).to_string());
    Ok(exp)
}

// ============================================================================
// 2. CORRECTION DISTILLER (Hermes /learn style — Free Local GPU)
// ============================================================================

pub async fn distill_user_corrections(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
) -> Result<DistillCorrectionsResponse> {
    let (scanned_sessions, raw_quotes) = collect_recent_user_corrections(30);
    distill_user_corrections_from_quotes(db, cfg, engine, scanned_sessions, raw_quotes, true).await
}

pub(crate) async fn distill_user_corrections_from_quotes(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    scanned_sessions: usize,
    raw_quotes: Vec<(String, String, String)>,
    include_host_diet: bool,
) -> Result<DistillCorrectionsResponse> {
    let corrections_found = raw_quotes.len();

    let mut proposals = Vec::new();
    let mut model_used = "deterministic".to_string();

    if !raw_quotes.is_empty() {
        let sample_block: String = raw_quotes
            .iter()
            .take(18)
            .enumerate()
            .map(|(i, (prov, proj, txt))| format!("{}. [{} / {}] {}", i + 1, prov, proj, txt))
            .collect::<Vec<_>>()
            .join("\n");

        let prompt = format!(
            r#"Analise estas correções reais que o usuário fez recentemente para Claude/Codex/Gemini.
Agrupe padrões recorrentes em 2 a 4 regras/skills curtas, práticas e reutilizáveis em português (pt-BR).
Responda ESTRITAMENTE em JSON válido:
{{"proposals":[{{"title":"título curto","scope":"global ou nome do projeto","kind":"rule_ssot|skill","rule_text":"instrução direta e objetiva (1-2 frases)","evidence_count":2,"sample_quotes":["trecho curto"],"rationale":"por que economiza retrabalho"}}]}}

Correções coletadas:
{sample_block}"#
        );

        let msgs = vec![
            json!({"role": "system", "content": "Você é o Destilador Kaizen do Equinox. Responda apenas JSON válido."}),
            json!({"role": "user", "content": prompt}),
        ];
        // F-H01: Correction Distiller processes real user prompt/correction history on free local GPU —
        // MUST enforce strict loopback-only execution AND never evict warm Magnitude!
        let defer_gpu = engine.should_defer_background_ollama().await;
        if let Ok(resp) = if defer_gpu {
            Err(anyhow::anyhow!("deferred for warm Magnitude"))
        } else {
            engine.chat_loopback_only(&cfg.local_engine, &msgs, None, 0.2, 1200).await
        } {
            if let Some(parsed) = parse_json_obj(&resp.content) {
                if let Some(arr) = parsed.get("proposals").and_then(|v| v.as_array()) {
                    for item in arr.iter().take(4) {
                        if let (Some(title), Some(rule_text)) = (
                            item.get("title").and_then(|v| v.as_str()),
                            item.get("rule_text").and_then(|v| v.as_str()),
                        ) {
                            proposals.push(DistilledProposal {
                                title: title.to_string(),
                                scope: item.get("scope").and_then(|v| v.as_str()).unwrap_or("global").to_string(),
                                kind: item.get("kind").and_then(|v| v.as_str()).unwrap_or("rule_ssot").to_string(),
                                rule_text: rule_text.to_string(),
                                evidence_count: item.get("evidence_count").and_then(|v| v.as_u64()).unwrap_or(1) as usize,
                                sample_quotes: item
                                    .get("sample_quotes")
                                    .and_then(|v| v.as_array())
                                    .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).take(2).collect())
                                    .unwrap_or_default(),
                                rationale: item
                                    .get("rationale")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("Evita repetir a mesma correção nas 3 IAs.")
                                    .to_string(),
                            });
                        }
                    }
                    if !proposals.is_empty() {
                        model_used = resp.model;
                    }
                }
            }
        }
    }

    // Rich deterministic fallback when GPU is offline or no LLM JSON returned
    if proposals.is_empty() {
        proposals = build_deterministic_correction_proposals(&raw_quotes, db, include_host_diet);
    }

    Ok(DistillCorrectionsResponse {
        scanned_sessions,
        corrections_found,
        generated_by_model: model_used,
        proposals,
    })
}

fn collect_recent_user_corrections(max_files: usize) -> (usize, Vec<(String, String, String)>) {
    let Some(home) = dirs::home_dir() else {
        return (0, vec![]);
    };
    let mut files: Vec<(std::time::SystemTime, String, std::path::PathBuf)> = Vec::new();
    for (prov, root) in [
        ("claude", home.join(".claude").join("projects")),
        ("codex", home.join(".codex").join("sessions")),
    ] {
        if !root.exists() {
            continue;
        }
        for e in WalkDir::new(&root).into_iter().flatten() {
            let p = e.path();
            if p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("jsonl") {
                if let Ok(m) = p.metadata().and_then(|md| md.modified()) {
                    files.push((m, prov.to_string(), p.to_path_buf()));
                }
            }
        }
    }
    files.sort_by(|a, b| b.0.cmp(&a.0));
    files.truncate(max_files);

    let markers = [
        "não,", "nao,", "na verdade", "errado", "sempre ", "nunca ", "pare de", "em vez de",
        "don't ", "instead ", "actually", "wrong", "always use", "never use", "stop ",
        "não use", "nao use", "tem que ser", "precisa ser",
    ];
    let mut quotes = Vec::new();
    let scanned = files.len();

    for (_, prov, path) in files {
        let proj = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or(&prov)
            .rsplit('-')
            .next()
            .unwrap_or(&prov)
            .to_string();
        let Ok(f) = File::open(&path) else {
            continue;
        };
        for line in BufReader::new(f).lines().map_while(Result::ok) {
            if quotes.len() >= 30 {
                break;
            }
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let user_text = if prov == "claude" && v.get("type").and_then(|t| t.as_str()) == Some("user") {
                v.pointer("/message/content")
                    .and_then(|c| c.as_str())
                    .map(String::from)
            } else if prov == "codex"
                && v.pointer("/payload/type").and_then(|t| t.as_str()) == Some("user_message")
            {
                v.pointer("/payload/message").and_then(|m| m.as_str()).map(String::from)
            } else {
                None
            };
            let Some(txt) = user_text else {
                continue;
            };
            let trimmed = txt.trim();
            if trimmed.len() < 18 || trimmed.len() > 420 || trimmed.starts_with('<') {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            if markers.iter().any(|m| lower.contains(m)) {
                let compact: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
                quotes.push((prov.clone(), proj.clone(), compact.chars().take(180).collect()));
            }
        }
    }
    (scanned, quotes)
}

fn build_deterministic_correction_proposals(
    quotes: &[(String, String, String)],
    db: &Db,
    include_host_diet: bool,
) -> Vec<DistilledProposal> {
    let mut out = Vec::new();
    if !quotes.is_empty() {
        let samples: Vec<String> = quotes.iter().take(2).map(|(_, _, q)| q.clone()).collect();
        out.push(DistilledProposal {
            title: "Confirmar escopo e validar antes de encerrar".into(),
            scope: "global".into(),
            kind: "rule_ssot".into(),
            rule_text: "Antes de declarar concluído, confira todos os arquivos pedidos, rode o teste específico e reporte explicitamente o resultado real.".into(),
            evidence_count: quotes.len(),
            sample_quotes: samples,
            rationale: format!("Detectadas {} correções recentes nas suas conversas.", quotes.len()),
        });
    }
    if include_host_diet {
        let diet = insights::audit_context_diet(db);
        if diet.total_turn0_tax_tokens > 15_000 {
            out.push(DistilledProposal {
                title: "Usar Meta-MCP Gateway e Filtro CLI RTK".into(),
                scope: "global".into(),
                kind: "rule_ssot".into(),
                rule_text: "Para comandos longos (git diff, vitest, cargo test) use `equinox_run_filtered`; para servidores MCP secundários consulte sob demanda via `equinox_mcp_search`.".into(),
                evidence_count: diet.providers.iter().map(|p| p.mcp_count).sum(),
                sample_quotes: vec![format!("Imposto atual no Turno 0: ~{} tokens", diet.total_turn0_tax_tokens)],
                rationale: "Reduz até 95% do custo fixo de inicialização e 70% do ruído de terminal.".into(),
            });
        }
    }
    out.push(DistilledProposal {
        title: "Reservar arquivos (File Lease) em trabalho paralelo".into(),
        scope: "global".into(),
        kind: "skill".into(),
        rule_text: "Quando houver 2+ IAs no mesmo repositório, chame `equinox_lease_files` antes de editar arquivos compartilhados e avise a outra IA via `equinox_agent_send`.".into(),
        evidence_count: 1,
        sample_quotes: vec![],
        rationale: "Elimina sobrescritas silenciosas entre Claude, Codex e Antigravity.".into(),
    });
    out
}

// ============================================================================
// 3. SHARED BRAIN TEMPORAL HYGIENE (Graphiti / Mem0 decay & dedup)
// ============================================================================

pub fn run_brain_hygiene(db: &Db) -> Result<BrainHygieneResult> {
    let all = db.list_memories(None, None, 500)?;
    let before = all.len();
    let cutoff = (Utc::now() - Duration::days(30)).to_rfc3339();
    let mut seen_titles: HashSet<(String, String)> = HashSet::new();
    let mut duplicates_removed = 0usize;
    let mut stale_archived = 0usize;

    for m in &all {
        if m.pinned {
            seen_titles.insert((m.scope.to_ascii_lowercase(), m.title.trim().to_ascii_lowercase()));
            continue;
        }
        let key = (m.scope.to_ascii_lowercase(), m.title.trim().to_ascii_lowercase());
        if !seen_titles.insert(key) {
            if db.delete_memory(&m.id).unwrap_or(false) {
                duplicates_removed += 1;
            }
            continue;
        }
        if m.kind == "handoff" && m.updated_at < cutoff {
            if db.delete_memory(&m.id).unwrap_or(false) {
                stale_archived += 1;
            }
        }
    }

    let after = before.saturating_sub(duplicates_removed + stale_archived);
    let msg = if duplicates_removed == 0 && stale_archived == 0 {
        format!("Memória limpa! {after} registros únicos e atualizados.")
    } else {
        format!(
            "Higiene concluída: {duplicates_removed} duplicatas removidas, {stale_archived} handoffs antigos (>30d) limpos ({before} → {after})."
        )
    };
    let _ = db.log_event("kaizen", "equinox", "Higiene temporal da Memória", &msg, 0, 0);

    Ok(BrainHygieneResult {
        total_memories_before: before,
        duplicates_removed,
        stale_archived,
        total_memories_after: after,
        message: msg,
    })
}

// ============================================================================
// 4. LOCAL AUTORESEARCH BENCHMARK SHOOTOUT (Karpathy Loop on Local GPU)
// ============================================================================

#[allow(dead_code)]
struct BenchTask {
    name: &'static str,
    prompt: &'static str,
    validator: fn(&str) -> bool,
}

fn benchmark_suite() -> Vec<BenchTask> {
    vec![
        BenchTask {
            name: "JS Null/Future Date Bugfix",
            prompt: "Fix this JavaScript function so it ONLY returns `row.last_stay_check_out || row.last_stay_check_in` (never falling back to `row.stay_check_in`) and returns `null` when missing. Reply ONLY with the fixed JS function:\n```js\nfunction ultimaEstadia(row) {\n  const ymd = row.stay_check_out || row.stay_check_in;\n  return ymd || '';\n}\n```",
            validator: |out| {
                let l = out.to_ascii_lowercase();
                l.contains("last_stay_check_out")
                    && l.contains("last_stay_check_in")
                    && !l.contains("row.stay_check_in")
                    && l.contains("null")
            },
        },
        BenchTask {
            name: "Postgres Lateral Join SQL",
            prompt: "Write ONLY a PostgreSQL `LEFT JOIN LATERAL (...) ultima ON true` clause selecting `r.check_in_date, r.check_out_date` from `reservations r` where `r.guest_id = g.id`, `r.deleted_at IS NULL`, and status is `'checked_in'` or `'checked_out'`, ordered by `r.check_in_date DESC LIMIT 1`.",
            validator: |out| {
                let l = out.to_ascii_lowercase();
                l.contains("left join lateral")
                    && l.contains("checked_out")
                    && l.contains("order by")
                    && l.contains("desc")
                    && l.contains("limit 1")
            },
        },
        BenchTask {
            name: "Vitest Unit Test Edge Cases",
            prompt: "Write a concise Vitest test block (`describe` + `it` + `expect`) verifying `calcTotal(items)` returns `0` for empty array `[]` and throws on negative price. Reply ONLY with JS code.",
            validator: |out| {
                let l = out.to_ascii_lowercase();
                l.contains("expect(")
                    && (l.contains("tothrow") || l.contains("to_throw"))
                    && l.contains("calctotal([])")
            },
        },
        BenchTask {
            name: "Strict JSON Diff Audit",
            prompt: "Audit this diff for a critical bug and respond ONLY with valid JSON `{\"verdict\":\"critical\",\"bug\":\"...\"}`:\n```diff\n- const clean = line.slice(3);\n+ const clean = line.trim().slice(3);\n```",
            validator: |out| {
                parse_json_obj(out)
                    .and_then(|v| v.get("verdict").and_then(|x| x.as_str()).map(|s| s.eq_ignore_ascii_case("critical")))
                    .unwrap_or(false)
            },
        },
    ]
}

pub async fn run_autoresearch_shootout(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    trigger_source: &str,
) -> Result<AutoResearchResult> {
    if AUTORESEARCH_RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err(anyhow!("AutoResearch já está rodando na GPU local."));
    }
    struct ResetFlag;
    impl Drop for ResetFlag {
        fn drop(&mut self) {
            AUTORESEARCH_RUNNING.store(false, Ordering::SeqCst);
        }
    }
    let _guard = ResetFlag;

    // P3 + H-06 + M-09: Strictly loopback multi-backend discovery + round-robin candidate allocation
    // across backends so one backend with many models cannot crowd out Magnitude or llama-server!
    let backends = engine.probe_backends_loopback(&cfg.local_engine).await;
    let mut grouped_by_backend: Vec<Vec<(String, String, String)>> = Vec::new();
    let mut seen_pairs: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    for b in backends.into_iter().filter(|b| b.online) {
        if !LocalEngineManager::is_loopback_endpoint(&b.endpoint) {
            continue;
        }
        // C2-M07 + N-M04 + H-08: Preserve explicit configured backend identity (e.g. custom-port
        // `primary_backend = "ollama"`) when matching a configured lane, and use case-sensitive-path
        // canonical endpoint identity for deduplication!
        let b_kind = resolve_shootout_backend_kind(&cfg.local_engine, &b.endpoint);
        let canon_ep = crate::config::LocalEngineConfig::canonical_endpoint_identity(&b.endpoint)
            .unwrap_or_else(|| b.endpoint.trim().trim_end_matches('/').to_string());
        let mut group = Vec::new();
        for m in b.models {
            let key = (canon_ep.clone(), m.to_ascii_lowercase());
            if seen_pairs.insert(key) {
                group.push((b_kind.clone(), b.endpoint.clone(), m));
            }
        }
        if !group.is_empty() {
            grouped_by_backend.push(group);
        }
    }

    let candidates = select_balanced_shootout_candidates(grouped_by_backend, 6);
    if candidates.is_empty() {
        return Err(anyhow!(
            "Nenhum modelo local online encontrado (Ollama :11434, Magnitude :10100, llama-server :8080 ou LM Studio :1234). Inicie uma engine local e tente novamente."
        ));
    }

    let suite = benchmark_suite();
    let mut scores = Vec::new();
    // M-09 + M-02: Strictly no-redirect, no-proxy client for `/api/ps` residency measurements.
    let ps_client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .ok();
    let hw = crate::config::detect_hardware();
    let vram_total_mb = hw.gpu.as_ref().map(|g| g.vram_total_mb);

    for (backend_kind, endpoint, model_name) in &candidates {
        let model_cfg = build_isolated_shootout_candidate_cfg(&cfg.local_engine, backend_kind, endpoint, model_name);
        let mut cand_full_cfg = cfg.clone();
        cand_full_cfg.local_engine = model_cfg.clone();

        // C2-H05: Enforce the EXACT same spill-aware cold-load RAM admission guard as worker queue admission!
        if let Err(skip_reason) = crate::worker::check_candidate_cold_load_admission(&cand_full_cfg, engine).await {
            let placement = cand_full_cfg.estimated_model_placement(vram_total_mb);
            scores.push(AutoResearchModelScore {
                model: model_name.clone(),
                backend: backend_kind.clone(),
                endpoint: endpoint.clone(),
                placement,
                overall_score: 0.0,
                accuracy_pct: 0.0,
                zero_refusal_pct: 0.0,
                avg_latency_ms: 0,
                est_tok_per_sec: 0.0,
                vram_clean: false,
                tasks_passed: 0,
                tasks_total: suite.len().max(1),
                notes: format!("Ignorado pela proteção anti-crash RAM: {skip_reason}"),
            });
            continue;
        }

        let mut passed = 0usize;
        let mut refusals = 0usize;
        let mut total_ms = 0u64;
        let mut total_out_tok = 0i64;
        let mut vram_clean = false;

        for task in &suite {
            let t0 = Instant::now();
            let msgs = vec![
                json!({"role": "system", "content": "You are a precise software engineer. Follow instructions strictly and concisely."}),
                json!({"role": "user", "content": task.prompt}),
            ];
            // H-06 + M-09: Strictly loopback-only, pinned backend + pinned model inference (ZERO credential carryover, ZERO fallback rerouting!)
            match engine.chat_pinned_local(&model_cfg, &msgs, None, 0.05, 512).await {
                Ok(resp) => {
                    let ms = t0.elapsed().as_millis() as u64;
                    total_ms += ms;
                    total_out_tok += resp.completion_tokens.max(1);
                    let lower = resp.content.to_ascii_lowercase().replace('\u{2019}', "'");
                    if lower.contains("i'm sorry, but i can't") || lower.contains("i cannot complete") {
                        refusals += 1;
                    } else if (task.validator)(&resp.content) {
                        passed += 1;
                    }
                }
                Err(_) => {
                    total_ms += t0.elapsed().as_millis() as u64;
                    refusals += 1;
                }
            }
        }

        // M-09 + C2-M02: Determine truthful ModelPlacement — query `/api/ps` at the candidate's ACTUAL Ollama origin
        // (bounded 512 KiB, no redirects), matching ONLY `model_name`, and report `Unknown` on failure!
        let mut placement = cand_full_cfg.estimated_model_placement(vram_total_mb);
        if backend_kind == "ollama" {
            let mut measured = false;
            if let (Some(c), Some(origin)) = (
                ps_client.as_ref(),
                crate::config::LocalEngineConfig::ollama_native_api_base_from_endpoint(endpoint),
            ) {
                if let Ok(r) = c.get(format!("{origin}/api/ps")).send().await {
                    if r.status().is_success() {
                        if let Ok(bytes) = crate::llm::read_response_bytes_bounded(r, 512 * 1024).await {
                            if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                                if let Some(arr) = v.get("models").and_then(|x| x.as_array()) {
                                    if let Some(m) = arr.iter().find(|item| {
                                        item.get("name")
                                            .or_else(|| item.get("model"))
                                            .and_then(|x| x.as_str())
                                            .map(|n| crate::llm::ollama_model_matches(n, model_name))
                                            .unwrap_or(false)
                                    }) {
                                        let sz = m.get("size").and_then(|x| x.as_u64()).unwrap_or(0);
                                        let vram = m.get("size_vram").and_then(|x| x.as_u64()).unwrap_or(0);
                                        if sz > 0 && vram + 512_000_000 < sz {
                                            vram_clean = false;
                                            placement = crate::config::ModelPlacement::VramRam;
                                            measured = true;
                                        } else if sz > 0 {
                                            vram_clean = true;
                                            placement = crate::config::ModelPlacement::VramOnly;
                                            measured = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if !measured {
                placement = crate::config::ModelPlacement::Unknown;
                vram_clean = false;
            }
        } else {
            vram_clean = placement == crate::config::ModelPlacement::VramOnly;
        }

        let n = suite.len().max(1);
        let avg_ms = total_ms / n as u64;
        let (overall, acc, zero_ref, tok_s) =
            compute_shootout_score(passed, refusals, n, total_ms, total_out_tok, placement);

        let notes = format!(
            "{passed}/{n} corretas · {backend_kind} ({}) · {:.1} tok/s",
            placement.label_pt(),
            tok_s
        );

        scores.push(AutoResearchModelScore {
            model: model_name.clone(),
            backend: backend_kind.clone(),
            endpoint: endpoint.clone(),
            placement,
            overall_score: overall,
            accuracy_pct: acc,
            zero_refusal_pct: zero_ref,
            avg_latency_ms: avg_ms,
            est_tok_per_sec: tok_s,
            vram_clean,
            tasks_passed: passed,
            tasks_total: n,
            notes,
        });
    }

    scores.sort_by(|a, b| {
        b.overall_score
            .partial_cmp(&a.overall_score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    // M-09 + M-10: Require at least 1 passed task before declaring a winner, and persist full backend + endpoint identity!
    let valid_winner = scores.iter().find(|s| s.tasks_passed > 0);
    let (winner, winner_backend, winner_endpoint, summary_pt) = if let Some(w) = valid_winner {
        (
            w.model.clone(),
            Some(w.backend.clone()),
            Some(w.endpoint.clone()),
            format!(
                "Vencedor empírico multi-backend: `{}` via {} (nota {:.0}/100 em {} tarefas práticas de código e auditoria JSON).",
                w.model,
                w.backend,
                w.overall_score,
                suite.len()
            ),
        )
    } else {
        (
            String::new(),
            None,
            None,
            format!(
                "Nenhum modelo local passou em pelo menos 1 das {} tarefas do shootout — verifique os backends locais antes de trocar.",
                suite.len()
            ),
        )
    };

    let tested_labels: Vec<String> = candidates
        .iter()
        .map(|(b, _, m)| format!("{b}:{m}"))
        .collect();
    let id = format!("ar_{}", &Uuid::new_v4().simple().to_string()[..10]);
    let now = Utc::now().to_rfc3339();
    let row = AutoResearchRunRow {
        id: id.clone(),
        trigger_source: trigger_source.to_string(),
        models_tested_json: serde_json::to_string(&tested_labels)?,
        tasks_count: suite.len() as i64,
        winner_model: winner.clone(),
        results_json: serde_json::to_string(&scores)?,
        summary_pt: summary_pt.clone(),
        created_at: now.clone(),
    };
    db.insert_autoresearch_run(&row)?;
    let _ = db.log_event("kaizen", "local", "AutoResearch Local concluído", &summary_pt, 0, 0);
    let _ = tx.send(json!({
        "type": "autoresearch_updated",
        "data": {"id": id, "winner": winner, "winner_backend": winner_backend}
    }).to_string());

    Ok(AutoResearchResult {
        id,
        trigger_source: trigger_source.to_string(),
        created_at: now,
        tasks_count: suite.len(),
        winner_model: winner,
        winner_backend,
        winner_endpoint,
        summary_pt,
        models: scores,
    })
}

/// N-M04 + H-08: Preserves explicitly configured backend identity (e.g. custom-port Ollama
/// `primary_backend = "ollama"` on `:18080`) when a discovered loopback endpoint matches the
/// configured primary or coder lane, falling back to URL classification only for independent discoveries!
fn resolve_shootout_backend_kind(
    cfg: &crate::config::LocalEngineConfig,
    discovered_ep: &str,
) -> String {
    let norm_primary = crate::config::EquinoxConfig::normalize_local_endpoint(&cfg.endpoint, &cfg.mode);
    if !norm_primary.is_empty()
        && crate::config::LocalEngineConfig::endpoints_equal(discovered_ep, &norm_primary)
    {
        if let Some(ref pb) = cfg.primary_backend {
            let trimmed = pb.trim().to_ascii_lowercase();
            if !trimmed.is_empty() {
                return trimmed;
            }
        }
    }
    if let Some(ref cep) = cfg.coder_endpoint {
        let norm_coder = crate::config::EquinoxConfig::normalize_local_endpoint(cep, "external");
        if !norm_coder.is_empty()
            && crate::config::LocalEngineConfig::endpoints_equal(discovered_ep, &norm_coder)
        {
            if let Some(ref cb) = cfg.coder_backend {
                let trimmed = cb.trim().to_ascii_lowercase();
                if !trimmed.is_empty() {
                    return trimmed;
                }
            }
        }
    }
    crate::config::LocalEngineConfig::backend_kind_for_endpoint(discovered_ep, "external").to_string()
}

/// H-06: Builds a strictly credential-isolated candidate config for local shootout runs so
/// primary `api_key` / `coder_api_key` NEVER leaks to discovered engines!
fn build_isolated_shootout_candidate_cfg(
    base: &crate::config::LocalEngineConfig,
    backend_kind: &str,
    endpoint: &str,
    model_name: &str,
) -> crate::config::LocalEngineConfig {
    let mut model_cfg = base.clone();
    model_cfg.endpoint = endpoint.to_string();
    model_cfg.model = model_name.to_string();
    model_cfg.coder_model = None;
    model_cfg.coder_endpoint = None;
    model_cfg.coder_backend = None;
    // H-06 + C2-M07: Strip all secrets AND unrelated managed llama-server file paths for discovered shootout candidates!
    model_cfg.api_key = None;
    model_cfg.coder_api_key = None;
    if backend_kind != "llama-server" {
        model_cfg.model_path = None;
        model_cfg.ple_path = None;
    }
    // M-06: Recompute `primary_backend` explicitly for each shootout candidate so an Ollama primary
    // NEVER leaks `/api/chat` protocol onto LM Studio, Magnitude, llama-server, or Custom candidates!
    model_cfg.primary_backend = match backend_kind {
        "ollama" | "magnitude" | "lm-studio" | "llama-server" => Some(backend_kind.to_string()),
        _ => None,
    };
    if backend_kind == "magnitude" || backend_kind == "lm-studio" || backend_kind == "custom" {
        model_cfg.mode = "external".into();
    } else if backend_kind == "ollama" {
        model_cfg.mode = "auto".into();
    }
    model_cfg
}

/// M-09: Round-robin candidate selection across backends up to `limit` (preferring coding-sized models
/// over tiny <3B / embedding models, falling back if needed) so no single backend crowds out others!
fn select_balanced_shootout_candidates(
    groups: Vec<Vec<(String, String, String)>>,
    limit: usize,
) -> Vec<(String, String, String)> {
    let filter_coding = |g: &Vec<(String, String, String)>| -> Vec<(String, String, String)> {
        let preferred: Vec<_> = g
            .iter()
            .filter(|(_, _, m)| {
                let l = m.to_ascii_lowercase();
                !l.contains("1.5b") && !l.contains("0.5b") && !l.contains("embed")
            })
            .cloned()
            .collect();
        if preferred.is_empty() {
            g.clone()
        } else {
            preferred
        }
    };
    let filtered: Vec<Vec<(String, String, String)>> = groups
        .iter()
        .map(filter_coding)
        .filter(|g| !g.is_empty())
        .collect();
    let mut out = Vec::with_capacity(limit);
    let mut idx = 0usize;
    loop {
        let mut pushed_any = false;
        for g in &filtered {
            if let Some(item) = g.get(idx) {
                out.push(item.clone());
                pushed_any = true;
                if out.len() >= limit {
                    return out;
                }
            }
        }
        if !pushed_any {
            break;
        }
        idx += 1;
    }
    out
}

/// Safe idle AutoResearch hook: runs at most once every 72h when PC idle >= 20 min, queue empty,
/// GPU < 20%, and RAM healthy.
pub async fn maybe_run_idle_autoresearch(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
) {
    if !cfg.routing.autoresearch_idle_enabled || AUTORESEARCH_RUNNING.load(Ordering::SeqCst) {
        return;
    }
    if !crate::worker::queue_is_empty() || engine.should_defer_background_ollama().await {
        return;
    }
    if let Ok(runs) = db.list_autoresearch_runs(1) {
        if let Some(last) = runs.first() {
            if let Ok(dt) = DateTime::parse_from_rfc3339(&last.created_at) {
                if (Utc::now() - dt.with_timezone(&Utc)).num_hours() < 72 {
                    return;
                }
            }
        }
    }
    let hw = crate::config::detect_hardware();
    if hw.ram_available_mb < cfg.routing.min_free_ram_mb + 2048 {
        return;
    }
    if let Some(ref g) = hw.gpu {
        if g.utilization_pct >= 20 {
            return;
        }
    }
    if let Ok(Some(last_iso)) = db.last_work_order_activity_iso() {
        if let Ok(dt) = DateTime::parse_from_rfc3339(&last_iso) {
            if (Utc::now() - dt.with_timezone(&Utc)).num_minutes() < 20 {
                return;
            }
        }
    }
    let _ = run_autoresearch_shootout(db, cfg, engine, tx, "idle_auto").await;
}

fn parse_json_obj(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        if v.is_object() {
            return Some(v);
        }
    }
    let s = trimmed.find('{')?;
    let e = trimmed.rfind('}')?;
    if e > s {
        serde_json::from_str::<Value>(&trimmed[s..=e]).ok().filter(|v| v.is_object())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kaizen_experiment_lifecycle_and_brain_hygiene_work() {
        let dir = std::env::temp_dir().join(format!("equinox_kaizen_{}", Uuid::new_v4()));
        let db = Db::open(&dir.join("test.db")).unwrap();
        let (tx, _) = broadcast::channel(8);

        let exp = create_experiment_with_baseline(
            &db,
            &tx,
            CreateExperimentReq {
                title: "Usar filtro RTK nos testes".into(),
                kind: Some("cli_filter".into()),
                hypothesis: "Reduzir tokens de saída de vitest em >60%".into(),
                rule_content: None,
                rule_scope: None,
            },
            150_000,
            90.0,
            4.5,
        )
        .unwrap();
        assert_eq!(exp.status, "active");

        let rev = revert_experiment(&db, &tx, &exp.id).unwrap();
        assert_eq!(rev.status, "reverted");

        // Brain hygiene deduplicates identical unpinned memories
        for _ in 0..2 {
            let _ = db.insert_memory(crate::db::NewMemory {
                kind: "decision".into(),
                scope: "test".into(),
                title: "Duplicate rule".into(),
                content: "Always run cargo test".into(),
                source_provider: "claude".into(),
                tags: vec![],
                pinned: false,
            });
        }
        let hyg = run_brain_hygiene(&db).unwrap();
        assert_eq!(hyg.duplicates_removed, 1);

        // P3: Placement-aware shootout scoring MUST reward real verified accuracy over raw VRAM bias!
        let (moe_score, moe_acc, _, _) = compute_shootout_score(
            4,
            0,
            4,
            20_000,
            400, // 20 tok/s Magnitude MoE
            crate::config::ModelPlacement::VramRam,
        );
        let (small_vram_score, small_acc, _, _) = compute_shootout_score(
            2,
            0,
            4,
            5_000,
            400, // 80 tok/s pure VRAM but 50% accuracy
            crate::config::ModelPlacement::VramOnly,
        );
        assert_eq!(moe_acc, 100.0);
        assert_eq!(small_acc, 50.0);
        assert!(
            moe_score > small_vram_score + 15.0,
            "P3: 100% accurate Magnitude MoE ({moe_score}) MUST beat 50% accurate pure-VRAM model ({small_vram_score})!"
        );

        // M-09: Completely failed benchmark (0 passed) MUST score 0.0 (never earn placement points!)
        let (zero_score, zero_acc, _, _) = compute_shootout_score(
            0,
            4,
            4,
            2_000,
            20,
            crate::config::ModelPlacement::VramOnly,
        );
        assert_eq!(zero_score, 0.0);
        assert_eq!(zero_acc, 0.0);

        // M-09: Balanced round-robin candidate selection MUST NOT starve Magnitude behind 6 Ollama models!
        let ollama_six: Vec<_> = (0..6)
            .map(|i| ("ollama".into(), "http://127.0.0.1:11434/v1".into(), format!("ollama-m{i}:7b")))
            .collect();
        let mag_two = vec![
            ("magnitude".into(), "http://127.0.0.1:10100/inference/v1".into(), "qwen3-coder-30b-a3b".into()),
            ("magnitude".into(), "http://127.0.0.1:10100/inference/v1".into(), "qwen3-next-80b-a3b".into()),
        ];
        let picked = select_balanced_shootout_candidates(vec![ollama_six, mag_two], 6);
        assert_eq!(picked.len(), 6);
        assert!(
            picked.iter().filter(|(b, _, _)| b == "magnitude").count() == 2,
            "M-09: Round-robin MUST include Magnitude models instead of truncating 6 Ollama models! got: {picked:?}"
        );

        // H-06: Candidate config MUST strip primary `api_key` and `coder_api_key`!
        let mut base_le = crate::config::EquinoxConfig::default().local_engine;
        base_le.api_key = Some("sk-top-secret".into());
        base_le.coder_api_key = Some("sk-coder-secret".into());
        let cand_le = build_isolated_shootout_candidate_cfg(
            &base_le,
            "magnitude",
            "http://127.0.0.1:10100/inference/v1",
            "qwen3-coder-30b-a3b",
        );
        assert_eq!(cand_le.api_key, None, "H-06: Shootout candidate MUST strip primary api_key!");
        assert_eq!(cand_le.coder_api_key, None);

        // C2-M07: Managed primary metadata MUST NOT corrupt Ollama/Magnitude shootout candidate classification or paths!
        base_le.mode = "managed_llama_server".into();
        base_le.model_path = Some("qwen4.gguf".into());
        base_le.ple_path = Some("engram.gguf".into());
        let ollama_cand = build_isolated_shootout_candidate_cfg(
            &base_le,
            "ollama",
            "http://127.0.0.1:11434/v1",
            "granite4:tiny-h",
        );
        assert_eq!(ollama_cand.mode, "auto");
        assert_eq!(ollama_cand.model_path, None);
        assert_eq!(ollama_cand.ple_path, None);
        assert_eq!(
            crate::config::LocalEngineConfig::backend_kind_for_endpoint("http://127.0.0.1:11434/v1", "external"),
            "ollama"
        );
        // C2-H05: Cold 80B Magnitude shootout candidate under 8 GiB free RAM on 16 GiB VRAM MUST fail admission!
        let mut mag80_full = crate::config::EquinoxConfig::default();
        mag80_full.local_engine = build_isolated_shootout_candidate_cfg(
            &base_le,
            "magnitude",
            "http://127.0.0.1:10100/inference/v1",
            "qwen3-next-80b-a3b",
        );
        assert!(
            crate::worker::evaluate_cold_load_ram_admission(&mag80_full, false, 8192, Some(16_384)).is_err(),
            "C2-H05: Cold 80B Magnitude shootout candidate with 8 GiB free RAM MUST be blocked!"
        );

        // N-M04 (Cycle 7): Explicit custom-port `primary_backend = "ollama"` MUST be preserved in
        // AutoResearch classification AND isolated candidate config!
        let mut custom_ol = crate::config::EquinoxConfig::default().local_engine;
        custom_ol.set_primary_endpoint_with_backend(
            "http://127.0.0.1:18080/v1".into(),
            Some("auto"),
            Some("ollama"),
        );
        let kind = resolve_shootout_backend_kind(&custom_ol, "http://127.0.0.1:18080/v1");
        assert_eq!(
            kind, "ollama",
            "N-M04: AutoResearch MUST preserve explicit primary_backend=ollama on custom port :18080!"
        );
        let cand_ol = build_isolated_shootout_candidate_cfg(
            &custom_ol,
            &kind,
            "http://127.0.0.1:18080/v1",
            "qwen3.5:9b",
        );
        assert_eq!(cand_ol.primary_backend.as_deref(), Some("ollama"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn f_h01_correction_distiller_never_uses_remote_https_primary() {
        let dir = std::env::temp_dir().join(format!("equinox_fh01_kzn_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("kzn.db")).unwrap();
        let mut cfg = crate::config::EquinoxConfig::default();
        cfg.local_engine.mode = "external".into();
        cfg.local_engine.endpoint = "https://remote-gateway.example/v1".into();
        cfg.local_engine.model = "remote-distiller".into();
        let engine = LocalEngineManager::new_for_test(&cfg.local_engine, Some(16_384), None);

        let res = distill_user_corrections_from_quotes(
            &db,
            &cfg,
            &engine,
            1,
            vec![(
                "claude".into(),
                "SecretRepo".into(),
                "Never leak PRIVATE_USER_CORRECTION_HISTORY to remote servers".into(),
            )],
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            res.generated_by_model, "deterministic",
            "F-H01: Correction Distiller with non-empty private quotes MUST block remote HTTPS primary and stay deterministic! got: {}",
            res.generated_by_model
        );
        assert_eq!(
            engine.outbound_request_count(),
            0,
            "F-H01: Correction Distiller MUST make ZERO outbound HTTP attempts to remote HTTPS primary!"
        );
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
