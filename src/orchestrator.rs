use crate::config::EquinoxConfig;
use crate::db::{
    AgentFileLease, AgentMessage, Db, Mission, MissionNode, MissionTemplate, MissionTemplateStep,
};
use crate::llm::LocalEngineManager;
use crate::worker::{self, DispatchWorkOrderReq};
use anyhow::{Result, anyhow};
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tokio::sync::broadcast;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseConflict {
    pub requested_file: String,
    pub held_by_provider: String,
    pub held_by_session: String,
    pub existing_pattern: String,
    pub reason: String,
    pub expires_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseAcquireResult {
    pub acquired: Vec<AgentFileLease>,
    pub conflicts: Vec<LeaseConflict>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AcquireLeaseReq {
    pub repo_path: String,
    pub files: Vec<String>,
    pub holder_provider: String,
    #[serde(default)]
    pub holder_session: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub ttl_mins: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SendAgentMsgReq {
    pub from_provider: String,
    pub to_provider: String,
    #[serde(default)]
    pub project: Option<String>,
    pub subject: String,
    pub body: String,
    #[serde(default)]
    pub thread_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionWithNodes {
    pub mission: Mission,
    pub nodes: Vec<MissionNode>,
    pub progress_pct: f64,
    pub ready_count: usize,
    pub running_count: usize,
    pub done_count: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub struct NewMissionNodeInput {
    pub title: String,
    pub spec: String,
    #[serde(default)]
    pub files_hint: Vec<String>,
    pub verify_cmd: Option<String>,
    #[serde(default)]
    pub assigned_engine: Option<String>,
    /// 0-based indices of prerequisite nodes in the same creation payload (or existing node IDs)
    #[serde(default)]
    pub depends_on_indices: Vec<usize>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateMissionReq {
    pub title: String,
    pub objective: String,
    pub repo_path: String,
    #[serde(default)]
    pub nodes: Vec<NewMissionNodeInput>,
}

// ============================================================================
// 1. ADVISORY FILE LEASES (MCP Agent Mail style)
// ============================================================================

fn normalize_path_key(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

fn patterns_overlap(a: &str, b: &str) -> bool {
    let na = normalize_path_key(a).trim_end_matches('*').to_string();
    let nb = normalize_path_key(b).trim_end_matches('*').to_string();
    if na.is_empty() || nb.is_empty() {
        return false;
    }
    na == nb || na.starts_with(&nb) || nb.starts_with(&na)
}

pub fn acquire_file_leases(
    db: &Db,
    tx: &broadcast::Sender<String>,
    req: AcquireLeaseReq,
) -> Result<LeaseAcquireResult> {
    if req.files.is_empty() {
        return Err(anyhow!("Informe ao menos 1 arquivo ou padrão em `files`."));
    }
    let ttl = req.ttl_mins.unwrap_or(15).clamp(2, 180);
    let now = Utc::now();
    let expires_at = (now + Duration::minutes(ttl)).to_rfc3339();
    let repo_norm = normalize_path_key(&req.repo_path);
    let holder_session = req
        .holder_session
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("{}-session", req.holder_provider));
    let reason = req.reason.unwrap_or_default();

    let existing = db.list_active_leases(None)?;
    let mut acquired = Vec::new();
    let mut conflicts = Vec::new();

    for file in req.files {
        let f_clean = file.trim().replace('\\', "/");
        if f_clean.is_empty() {
            continue;
        }
        let conflicting = existing.iter().find(|l| {
            normalize_path_key(&l.repo_path) == repo_norm
                && patterns_overlap(&l.file_pattern, &f_clean)
                && !(l.holder_provider.eq_ignore_ascii_case(&req.holder_provider)
                    && l.holder_session == holder_session)
        });
        if let Some(c) = conflicting {
            conflicts.push(LeaseConflict {
                requested_file: f_clean,
                held_by_provider: c.holder_provider.clone(),
                held_by_session: c.holder_session.clone(),
                existing_pattern: c.file_pattern.clone(),
                reason: c.reason.clone(),
                expires_at: c.expires_at.clone(),
            });
            continue;
        }
        let lease = AgentFileLease {
            id: format!("lse_{}", &Uuid::new_v4().simple().to_string()[..10]),
            repo_path: req.repo_path.clone(),
            file_pattern: f_clean,
            holder_provider: req.holder_provider.clone(),
            holder_session: holder_session.clone(),
            reason: reason.clone(),
            expires_at: expires_at.clone(),
            created_at: now.to_rfc3339(),
        };
        db.insert_file_lease(&lease)?;
        acquired.push(lease);
    }

    if !acquired.is_empty() {
        let _ = db.log_event(
            "orchestrator",
            &req.holder_provider,
            &format!("File Lease: {} arquivo(s) reservados ({ttl}m)", acquired.len()),
            &acquired
                .iter()
                .map(|l| l.file_pattern.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            0,
            0,
        );
        let _ = tx.send(json!({"type": "orchestrator_updated", "data": {"leases": acquired.len()}}).to_string());
    }

    Ok(LeaseAcquireResult { acquired, conflicts })
}

// ============================================================================
// 2. ASYNC AGENT INBOX (Claude <-> Codex <-> Gemini)
// ============================================================================

pub fn send_agent_message(
    db: &Db,
    tx: &broadcast::Sender<String>,
    req: SendAgentMsgReq,
) -> Result<AgentMessage> {
    if req.subject.trim().is_empty() || req.body.trim().is_empty() {
        return Err(anyhow!("Assunto e mensagem são obrigatórios."));
    }
    let msg = AgentMessage {
        id: format!("msg_{}", &Uuid::new_v4().simple().to_string()[..10]),
        from_provider: req.from_provider.trim().to_ascii_lowercase(),
        to_provider: req.to_provider.trim().to_ascii_lowercase(),
        project: req.project.unwrap_or_else(|| "global".into()),
        subject: req.subject.trim().to_string(),
        body: req.body.trim().to_string(),
        thread_id: req
            .thread_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("thr_{}", &Uuid::new_v4().simple().to_string()[..8])),
        status: "unread".into(),
        created_at: Utc::now().to_rfc3339(),
    };
    db.insert_agent_message(&msg)?;
    let _ = db.log_event(
        "agent_mail",
        &msg.from_provider,
        &format!("Inbox {} → {}: {}", msg.from_provider, msg.to_provider, msg.subject),
        &msg.body.chars().take(160).collect::<String>(),
        0,
        0,
    );
    let _ = tx.send(json!({"type": "orchestrator_updated", "data": {"message_id": msg.id}}).to_string());
    Ok(msg)
}

// ============================================================================
// 3. MISSION DAG BOARD (Beads / Vibe Kanban style)
// ============================================================================

pub fn create_mission_with_nodes(
    db: &Db,
    tx: &broadcast::Sender<String>,
    req: CreateMissionReq,
) -> Result<MissionWithNodes> {
    if req.title.trim().is_empty() || req.repo_path.trim().is_empty() {
        return Err(anyhow!("Título e pasta do repositório são obrigatórios."));
    }
    let now = Utc::now().to_rfc3339();
    let mission = Mission {
        id: format!("msn_{}", &Uuid::new_v4().simple().to_string()[..10]),
        title: req.title.trim().to_string(),
        objective: req.objective.trim().to_string(),
        repo_path: req.repo_path.trim().to_string(),
        status: "active".into(),
        created_at: now.clone(),
        updated_at: now.clone(),
    };
    db.insert_mission(&mission)?;

    let mut ids: Vec<String> = Vec::new();
    for _ in 0..req.nodes.len() {
        ids.push(format!("bd_{}", &Uuid::new_v4().simple().to_string()[..8]));
    }

    let mut nodes = Vec::new();
    for (idx, inp) in req.nodes.into_iter().enumerate() {
        let deps: Vec<String> = inp
            .depends_on_indices
            .into_iter()
            .filter_map(|di| if di < idx { ids.get(di).cloned() } else { None })
            .collect();
        let status = if deps.is_empty() { "ready" } else { "blocked" };
        let engine = inp
            .assigned_engine
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| matches!(s.as_str(), "local" | "codex" | "gemini" | "claude"))
            .unwrap_or_else(|| "local".into());
        let node = MissionNode {
            id: ids[idx].clone(),
            mission_id: mission.id.clone(),
            title: inp.title.trim().to_string(),
            spec: inp.spec.trim().to_string(),
            files_hint: inp.files_hint,
            verify_cmd: inp.verify_cmd.filter(|s| !s.trim().is_empty()),
            assigned_engine: engine,
            depends_on: deps,
            status: status.into(),
            work_order_id: None,
            output_summary: None,
            position_idx: idx as i64,
            created_at: now.clone(),
            updated_at: now.clone(),
        };
        db.insert_mission_node(&node)?;
        nodes.push(node);
    }

    let _ = tx.send(json!({"type": "orchestrator_updated", "data": {"mission_id": mission.id}}).to_string());
    Ok(summarize_mission(mission, nodes))
}

/// Uses the free local GPU (with clean 3-bead deterministic fallback) to decompose a high-level
/// objective into an executable DAG of typed Beads with Hybrid engine assignments.
pub async fn plan_mission_beads(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    title: &str,
    objective: &str,
    repo_path: &str,
) -> Result<MissionWithNodes> {
    let prompt = format!(
        r#"Decompose this software engineering mission into 3 to 4 small, concrete DAG beads (tasks) with explicit dependencies.
Routing rule:
- Core multi-file logic / complex architecture -> "codex" or "claude"
- Isolated unit tests, i18n, mocks, small helpers (1-2 files) -> "local"

Respond ONLY with valid JSON:
{{"beads":[{{"title":"short step title","spec":"concrete instructions","files_hint":["optional/path"],"verify_cmd":"optional command","assigned_engine":"codex|claude|gemini|local","depends_on_indices":[]}}]}}

Mission Title: {title}
Repo: {repo_path}
Objective: {objective}"#
    );

    let mut planned: Vec<NewMissionNodeInput> = Vec::new();
    let msgs = vec![
        json!({"role": "system", "content": "You are Equinox's DAG Mission Planner. Output strict valid JSON only."}),
        json!({"role": "user", "content": prompt}),
    ];
    if let Ok(resp) = engine.chat(&cfg.local_engine, &msgs, None, 0.2, 1200).await {
        if let Some(parsed) = parse_json(&resp.content) {
            if let Some(arr) = parsed.get("beads").and_then(|v| v.as_array()) {
                for item in arr.iter().take(5) {
                    if let (Some(bt), Some(bs)) = (
                        item.get("title").and_then(|v| v.as_str()),
                        item.get("spec").and_then(|v| v.as_str()),
                    ) {
                        planned.push(NewMissionNodeInput {
                            title: bt.to_string(),
                            spec: bs.to_string(),
                            files_hint: item
                                .get("files_hint")
                                .and_then(|v| v.as_array())
                                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                                .unwrap_or_default(),
                            verify_cmd: item.get("verify_cmd").and_then(|v| v.as_str()).map(String::from),
                            assigned_engine: item.get("assigned_engine").and_then(|v| v.as_str()).map(String::from),
                            depends_on_indices: item
                                .get("depends_on_indices")
                                .and_then(|v| v.as_array())
                                .map(|a| a.iter().filter_map(|x| x.as_u64().map(|u| u as usize)).collect())
                                .unwrap_or_default(),
                        });
                    }
                }
            }
        }
    }

    if planned.is_empty() {
        planned = vec![
            NewMissionNodeInput {
                title: "1. Implementação principal".into(),
                spec: format!("Implementar a lógica central de: {objective}"),
                files_hint: vec![],
                verify_cmd: None,
                assigned_engine: Some("codex".into()),
                depends_on_indices: vec![],
            },
            NewMissionNodeInput {
                title: "2. Testes unitários isolados".into(),
                spec: format!("Criar/atualizar testes unitários cobrindo casos de borda para: {objective}"),
                files_hint: vec![],
                verify_cmd: None,
                assigned_engine: Some("local".into()),
                depends_on_indices: vec![0],
            },
            NewMissionNodeInput {
                title: "3. Revisão final & handoff".into(),
                spec: format!("Auditar diff, validar regressões e documentar entrega de: {title}"),
                files_hint: vec![],
                verify_cmd: None,
                assigned_engine: Some("claude".into()),
                depends_on_indices: vec![0, 1],
            },
        ];
    }

    create_mission_with_nodes(
        db,
        tx,
        CreateMissionReq {
            title: title.to_string(),
            objective: objective.to_string(),
            repo_path: repo_path.to_string(),
            nodes: planned,
        },
    )
}

/// Synchronizes mission nodes against their linked Work Orders and unlocks newly unblocked beads!
pub fn recompute_mission_statuses(db: &Db, mission_id: &str) -> Result<Vec<MissionNode>> {
    let mut nodes = db.list_mission_nodes(mission_id)?;

    // 1. Sync running/linked nodes with live WorkOrder status
    for n in &mut nodes {
        if let Some(ref wo_id) = n.work_order_id {
            if let Ok(Some(wo)) = db.get_work_order(wo_id) {
                let next_status = match wo.status.as_str() {
                    "succeeded" | "applied" | "escalated" => "done",
                    "failed" => "failed",
                    "running" | "queued" => "running",
                    _ => n.status.as_str(),
                };
                let next_sum = wo.summary.or(wo.error);
                if n.status != next_status || n.output_summary != next_sum {
                    n.status = next_status.to_string();
                    n.output_summary = next_sum;
                    let _ = db.update_mission_node(n);
                }
            }
        }
    }

    // 2. Topological unlock: any `blocked` node whose dependencies are ALL `done` becomes `ready`
    let done_ids: HashSet<String> = nodes
        .iter()
        .filter(|n| n.status == "done")
        .map(|n| n.id.clone())
        .collect();
    for n in &mut nodes {
        if n.status == "blocked" && n.depends_on.iter().all(|d| done_ids.contains(d)) {
            n.status = "ready".into();
            let _ = db.update_mission_node(n);
        }
    }

    // 3. Mark parent mission `done` if all beads are `done`
    if !nodes.is_empty() && nodes.iter().all(|n| n.status == "done") {
        let _ = db.update_mission_status(mission_id, "done");
    }

    Ok(nodes)
}

// ---------- PARTITURAS (REUSABLE MISSION TEMPLATES) ----------

pub fn ensure_default_templates(db: &Db) -> Result<Vec<MissionTemplate>> {
    let existing = db.list_mission_templates()?;
    if existing.iter().any(|t| t.built_in) {
        return Ok(existing);
    }
    let now = Utc::now().to_rfc3339();
    let defaults = vec![
        MissionTemplate {
            id: "tpl_squad_feature".into(),
            name: "Squad Feature Completa".into(),
            description: "Claude arquiteta, GPU local escreve testes isolados a custo zero e Codex faz o polimento final.".into(),
            category: "feature".into(),
            built_in: true,
            steps: vec![
                MissionTemplateStep {
                    title: "Arquitetura & implementação".into(),
                    role: "Arquiteto".into(),
                    spec_template: "Projetar e implementar o núcleo da funcionalidade: {goal}".into(),
                    assigned_engine: "claude".into(),
                    depends_on_indices: vec![],
                    verify_cmd: None,
                },
                MissionTemplateStep {
                    title: "Testes unitários & mocks".into(),
                    role: "Testador Local".into(),
                    spec_template: "Criar testes unitários isolados cobrindo casos felizes e de borda para: {goal}".into(),
                    assigned_engine: "local".into(),
                    depends_on_indices: vec![0],
                    verify_cmd: None,
                },
                MissionTemplateStep {
                    title: "Revisão & acabamento".into(),
                    role: "Revisor".into(),
                    spec_template: "Revisar o diff completo, eliminar regressões e fechar handoff de: {goal}".into(),
                    assigned_engine: "codex".into(),
                    depends_on_indices: vec![0, 1],
                    verify_cmd: None,
                },
            ],
            created_at: now.clone(),
        },
        MissionTemplate {
            id: "tpl_bug_hunt".into(),
            name: "Caça-Bug Cirúrgico".into(),
            description: "GPU local comprime logs e reproduz o erro, Claude corrige a causa raiz e a GPU local cria teste de regressão.".into(),
            category: "bugfix".into(),
            built_in: true,
            steps: vec![
                MissionTemplateStep {
                    title: "Triagem & reprodução".into(),
                    role: "Analista Local".into(),
                    spec_template: "Isolar o arquivo/linha exata e reproduzir o bug descrito em: {goal}".into(),
                    assigned_engine: "local".into(),
                    depends_on_indices: vec![],
                    verify_cmd: None,
                },
                MissionTemplateStep {
                    title: "Correção na causa raiz".into(),
                    role: "Especialista".into(),
                    spec_template: "Aplicar correção mínima e segura na causa raiz de: {goal}".into(),
                    assigned_engine: "claude".into(),
                    depends_on_indices: vec![0],
                    verify_cmd: None,
                },
                MissionTemplateStep {
                    title: "Teste de regressão".into(),
                    role: "Testador Local".into(),
                    spec_template: "Adicionar teste de regressão automatizado garantindo que o bug nunca volte: {goal}".into(),
                    assigned_engine: "local".into(),
                    depends_on_indices: vec![1],
                    verify_cmd: None,
                },
            ],
            created_at: now.clone(),
        },
        MissionTemplate {
            id: "tpl_pr_audit".into(),
            name: "Auditoria de PR & Segurança".into(),
            description: "Revisão cruzada entre Codex, Antigravity e resumo final na GPU local sem gastar contexto duplo.".into(),
            category: "review".into(),
            built_in: true,
            steps: vec![
                MissionTemplateStep {
                    title: "Revisão de código & segurança".into(),
                    role: "Auditor".into(),
                    spec_template: "Auditar segurança, tratamento de erro e edge cases do diff em: {goal}".into(),
                    assigned_engine: "codex".into(),
                    depends_on_indices: vec![],
                    verify_cmd: None,
                },
                MissionTemplateStep {
                    title: "Validação de impacto & UX".into(),
                    role: "Revisor de Sistema".into(),
                    spec_template: "Checar impacto arquitetural, performance e contratos públicos para: {goal}".into(),
                    assigned_engine: "gemini".into(),
                    depends_on_indices: vec![],
                    verify_cmd: None,
                },
                MissionTemplateStep {
                    title: "Checklist consolidado".into(),
                    role: "Relator Local".into(),
                    spec_template: "Consolidar achados em checklist curto e objetivo com prioridades para: {goal}".into(),
                    assigned_engine: "local".into(),
                    depends_on_indices: vec![0, 1],
                    verify_cmd: None,
                },
            ],
            created_at: now.clone(),
        },
        MissionTemplate {
            id: "tpl_safe_refactor".into(),
            name: "Refatoração Segura".into(),
            description: "Primeiro blinda o comportamento com testes na GPU local, depois o Codex refatora com confiança.".into(),
            category: "refactor".into(),
            built_in: true,
            steps: vec![
                MissionTemplateStep {
                    title: "Testes de caracterização".into(),
                    role: "Guardião Local".into(),
                    spec_template: "Escrever testes garantindo o comportamento atual antes de mexer em: {goal}".into(),
                    assigned_engine: "local".into(),
                    depends_on_indices: vec![],
                    verify_cmd: None,
                },
                MissionTemplateStep {
                    title: "Refatoração limpa".into(),
                    role: "Engenheiro".into(),
                    spec_template: "Simplificar e modularizar o código mantendo 100% dos testes verdes: {goal}".into(),
                    assigned_engine: "codex".into(),
                    depends_on_indices: vec![0],
                    verify_cmd: None,
                },
            ],
            created_at: now,
        },
    ];
    for tpl in &defaults {
        let _ = db.upsert_mission_template(tpl);
    }
    db.list_mission_templates()
}

#[derive(Debug, Clone, Deserialize)]
pub struct SaveTemplateReq {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub category: Option<String>,
    pub steps: Vec<MissionTemplateStep>,
}

pub fn save_custom_template(db: &Db, req: SaveTemplateReq) -> Result<MissionTemplate> {
    if req.name.trim().is_empty() || req.steps.is_empty() {
        return Err(anyhow!("Informe nome e pelo menos 1 etapa na Partitura."));
    }
    let tpl = MissionTemplate {
        id: format!("tpl_{}", &Uuid::new_v4().simple().to_string()[..8]),
        name: req.name.trim().to_string(),
        description: req.description.trim().to_string(),
        category: req
            .category
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "custom".into()),
        built_in: false,
        steps: req.steps,
        created_at: Utc::now().to_rfc3339(),
    };
    db.upsert_mission_template(&tpl)?;
    Ok(tpl)
}

#[derive(Debug, Clone, Deserialize)]
pub struct LaunchTemplateReq {
    pub repo_path: String,
    pub goal: String,
    #[serde(default)]
    pub title: Option<String>,
}

pub fn launch_template(
    db: &Db,
    tx: &broadcast::Sender<String>,
    template_id: &str,
    req: LaunchTemplateReq,
) -> Result<MissionWithNodes> {
    let list = ensure_default_templates(db)?;
    let tpl = list
        .into_iter()
        .find(|t| t.id == template_id)
        .ok_or_else(|| anyhow!("Partitura `{template_id}` não encontrada."))?;
    let goal = req.goal.trim();
    if goal.is_empty() {
        return Err(anyhow!("Descreva o objetivo da missão."));
    }
    let mission_title = req
        .title
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("{} · {}", tpl.name, goal.chars().take(42).collect::<String>()));
    let nodes = tpl
        .steps
        .into_iter()
        .map(|s| NewMissionNodeInput {
            title: s.title,
            spec: s.spec_template.replace("{goal}", goal),
            files_hint: vec![],
            verify_cmd: s.verify_cmd,
            assigned_engine: Some(s.assigned_engine),
            depends_on_indices: s.depends_on_indices,
        })
        .collect();
    create_mission_with_nodes(
        db,
        tx,
        CreateMissionReq {
            title: mission_title,
            objective: goal.to_string(),
            repo_path: req.repo_path,
            nodes,
        },
    )
}

// ---------- CONNECTED PROJECT MARKDOWN NOTES (REAL .MD ON DISK) ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectNote {
    pub name: String,
    pub path: String,
    pub content: String,
    pub updated_at: String,
}

fn notes_dir_for(repo_path: Option<&str>) -> PathBuf {
    if let Some(raw) = repo_path.map(str::trim).filter(|s| !s.is_empty()) {
        let p = Path::new(raw);
        if p.is_dir() {
            return p.join(".equinox").join("notes");
        }
    }
    EquinoxConfig::home_dir().join("notes")
}

fn sanitize_note_filename(name: &str) -> Result<String> {
    let base = name
        .trim()
        .trim_end_matches(".md")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == ' ' {
                c
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim()
        .replace(' ', "-");
    if base.is_empty() {
        return Err(anyhow!("Nome de nota inválido."));
    }
    Ok(format!("{base}.md"))
}

pub fn list_project_notes(repo_path: Option<&str>) -> Result<Vec<ProjectNote>> {
    let dir = notes_dir_for(repo_path);
    if !dir.is_dir() {
        return Ok(vec![]);
    }
    let mut notes = Vec::new();
    for entry in std::fs::read_dir(&dir)?.flatten() {
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("md") {
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("nota.md")
                .to_string();
            let content = std::fs::read_to_string(&path).unwrap_or_default();
            let updated_at = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .map(chrono::DateTime::<Utc>::from)
                .map(|d| d.to_rfc3339())
                .unwrap_or_else(|| Utc::now().to_rfc3339());
            notes.push(ProjectNote {
                name,
                path: path.to_string_lossy().to_string(),
                content,
                updated_at,
            });
        }
    }
    notes.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(notes)
}

pub fn save_project_note(
    repo_path: Option<&str>,
    name: &str,
    content: &str,
) -> Result<ProjectNote> {
    let dir = notes_dir_for(repo_path);
    std::fs::create_dir_all(&dir)?;
    let fname = sanitize_note_filename(name)?;
    let full = dir.join(&fname);
    std::fs::write(&full, content)?;
    Ok(ProjectNote {
        name: fname,
        path: full.to_string_lossy().to_string(),
        content: content.to_string(),
        updated_at: Utc::now().to_rfc3339(),
    })
}

pub fn delete_project_note(repo_path: Option<&str>, name: &str) -> Result<bool> {
    let dir = notes_dir_for(repo_path);
    let fname = sanitize_note_filename(name)?;
    let full = dir.join(&fname);
    if full.is_file() {
        std::fs::remove_file(full)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

pub fn list_missions_with_nodes(db: &Db, limit: usize) -> Result<Vec<MissionWithNodes>> {
    let missions = db.list_missions(limit)?;
    let mut out = Vec::new();
    for m in missions {
        let nodes = recompute_mission_statuses(db, &m.id)?;
        out.push(summarize_mission(m, nodes));
    }
    Ok(out)
}

/// Dispatches all currently `ready` beads of a mission into Equinox's Hybrid Execution Engine!
pub async fn dispatch_ready_wave(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    mission_id: &str,
) -> Result<Vec<MissionNode>> {
    let mission = db
        .list_missions(100)?
        .into_iter()
        .find(|m| m.id == mission_id)
        .ok_or_else(|| anyhow!("Missão `{mission_id}` não encontrada."))?;
    let mut nodes = recompute_mission_statuses(db, mission_id)?;
    let mut dispatched = Vec::new();

    for n in &mut nodes {
        if n.status != "ready" {
            continue;
        }
        let req = DispatchWorkOrderReq {
            title: format!("[{}] {}", mission.title, n.title),
            spec: n.spec.clone(),
            repo_path: mission.repo_path.clone(),
            files_hint: n.files_hint.clone(),
            verify_cmd: n.verify_cmd.clone(),
            use_worktree: None,
            requested_by: "mission_dag".into(),
            max_steps: None,
            escalate_to: Some("claude".into()),
            target_engine: Some(n.assigned_engine.clone()),
        };
        let wo = worker::create_work_order(db, cfg, req)?;
        n.status = "running".into();
        n.work_order_id = Some(wo.id.clone());
        db.update_mission_node(n)?;

        let db_c = db.clone();
        let cfg_c = cfg.clone();
        let eng_c = engine.clone();
        let tx_c = tx.clone();
        let wo_id = wo.id.clone();
        let mid_c = mission_id.to_string();
        tokio::spawn(async move {
            let _ = worker::execute_work_order(db_c.clone(), cfg_c, eng_c, tx_c.clone(), wo_id).await;
            let _ = recompute_mission_statuses(&db_c, &mid_c);
            let _ = tx_c.send(json!({"type": "orchestrator_updated", "data": {"mission_id": mid_c}}).to_string());
        });
        dispatched.push(n.clone());
    }

    let _ = tx.send(json!({"type": "orchestrator_updated", "data": {"mission_id": mission_id, "dispatched": dispatched.len()}}).to_string());
    Ok(dispatched)
}

fn summarize_mission(mission: Mission, nodes: Vec<MissionNode>) -> MissionWithNodes {
    let total = nodes.len().max(1);
    let done_count = nodes.iter().filter(|n| n.status == "done").count();
    let ready_count = nodes.iter().filter(|n| n.status == "ready").count();
    let running_count = nodes.iter().filter(|n| n.status == "running").count();
    let progress_pct = ((done_count as f64 / total as f64) * 1000.0).round() / 10.0;
    MissionWithNodes {
        mission,
        nodes,
        progress_pct,
        ready_count,
        running_count,
        done_count,
    }
}

fn parse_json(raw: &str) -> Option<Value> {
    let t = raw.trim();
    if let Ok(v) = serde_json::from_str::<Value>(t) {
        if v.is_object() {
            return Some(v);
        }
    }
    let s = t.find('{')?;
    let e = t.rfind('}')?;
    if e > s {
        serde_json::from_str::<Value>(&t[s..=e]).ok().filter(|v| v.is_object())
    } else {
        None
    }
}

/// Used by `brain::build_compact_digest` so any AI calling `equinox_get_context`
/// immediately sees active unread Agent Inbox notes and File Leases!
pub fn build_orchestrator_context_snippet(db: &Db, caller_provider: &str) -> String {
    let unread = db
        .list_agent_messages(Some(caller_provider), true, 4)
        .unwrap_or_default();
    let leases = db.list_active_leases(None).unwrap_or_default();
    if unread.is_empty() && leases.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    if !unread.is_empty() {
        out.push_str("\n## Unread Agent Inbox Messages (MCP Agent Mail)\n");
        for m in unread {
            out.push_str(&format!(
                "- **[{} → {} | {}]** {}: {}\n",
                m.from_provider,
                m.to_provider,
                m.project,
                m.subject,
                m.body.chars().take(160).collect::<String>()
            ));
        }
    }
    if !leases.is_empty() {
        let mut by_repo: HashMap<String, Vec<String>> = HashMap::new();
        for l in leases.iter().take(8) {
            by_repo
                .entry(l.repo_path.clone())
                .or_default()
                .push(format!("`{}` (by {})", l.file_pattern, l.holder_provider));
        }
        out.push_str("\n## Active File Leases (Avoid Editing Reserved Files)\n");
        for (repo, items) in by_repo {
            out.push_str(&format!("- `{repo}`: {}\n", items.join(", ")));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_leases_detect_conflicts_and_mission_dag_unlocks_topologically() {
        let dir = std::env::temp_dir().join(format!("equinox_orch_{}", Uuid::new_v4()));
        let db = Db::open(&dir.join("test.db")).unwrap();
        let (tx, _) = broadcast::channel(8);

        // Claude reserves src/api.rs
        let r1 = acquire_file_leases(
            &db,
            &tx,
            AcquireLeaseReq {
                repo_path: "D:/Dev/Equinox".into(),
                files: vec!["src/api.rs".into()],
                holder_provider: "claude".into(),
                holder_session: Some("c1".into()),
                reason: Some("Adding v3 routes".into()),
                ttl_mins: Some(15),
            },
        )
        .unwrap();
        assert_eq!(r1.acquired.len(), 1);
        assert!(r1.conflicts.is_empty());

        // Codex tries to reserve the same file -> clean conflict warning!
        let r2 = acquire_file_leases(
            &db,
            &tx,
            AcquireLeaseReq {
                repo_path: "D:\\Dev\\Equinox".into(),
                files: vec!["src/api.rs".into(), "src/other.rs".into()],
                holder_provider: "codex".into(),
                holder_session: Some("x1".into()),
                reason: Some("Refactor".into()),
                ttl_mins: Some(10),
            },
        )
        .unwrap();
        assert_eq!(r2.conflicts.len(), 1);
        assert_eq!(r2.conflicts[0].held_by_provider, "claude");
        assert_eq!(r2.acquired.len(), 1);

        // Mission DAG: Node 1 depends on Node 0 -> starts blocked, unlocks when Node 0 completes!
        let m = create_mission_with_nodes(
            &db,
            &tx,
            CreateMissionReq {
                title: "Test DAG".into(),
                objective: "Build and test feature".into(),
                repo_path: "D:/Dev/Equinox".into(),
                nodes: vec![
                    NewMissionNodeInput {
                        title: "Core logic".into(),
                        spec: "Write core".into(),
                        files_hint: vec![],
                        verify_cmd: None,
                        assigned_engine: Some("codex".into()),
                        depends_on_indices: vec![],
                    },
                    NewMissionNodeInput {
                        title: "Unit tests".into(),
                        spec: "Write tests".into(),
                        files_hint: vec![],
                        verify_cmd: None,
                        assigned_engine: Some("local".into()),
                        depends_on_indices: vec![0],
                    },
                ],
            },
        )
        .unwrap();
        assert_eq!(m.nodes[0].status, "ready");
        assert_eq!(m.nodes[1].status, "blocked");

        let mut n0 = m.nodes[0].clone();
        n0.status = "done".into();
        db.update_mission_node(&n0).unwrap();

        let recomputed = recompute_mission_statuses(&db, &m.mission.id).unwrap();
        assert_eq!(recomputed[1].status, "ready");

        // Partituras seeding & 1-click launch + connected .md project notes
        let templates = ensure_default_templates(&db).unwrap();
        assert!(templates.len() >= 4);
        let launched = launch_template(
            &db,
            &tx,
            "tpl_squad_feature",
            LaunchTemplateReq {
                repo_path: dir.to_string_lossy().to_string(),
                goal: "Adicionar exportação CSV".into(),
                title: None,
            },
        )
        .unwrap();
        assert_eq!(launched.nodes.len(), 3);
        assert_eq!(launched.nodes[0].assigned_engine, "claude");
        assert_eq!(launched.nodes[1].assigned_engine, "local");

        let saved_note = save_project_note(
            Some(&dir.to_string_lossy()),
            "arquitetura-csv",
            "# Plano CSV\nUsar streaming.",
        )
        .unwrap();
        assert_eq!(saved_note.name, "arquitetura-csv.md");
        let notes = list_project_notes(Some(&dir.to_string_lossy())).unwrap();
        assert_eq!(notes.len(), 1);
        assert!(delete_project_note(Some(&dir.to_string_lossy()), "arquitetura-csv").unwrap());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
