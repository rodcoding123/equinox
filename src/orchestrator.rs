use crate::config::EquinoxConfig;
use crate::db::{AgentFileLease, AgentMessage, Db, Mission, MissionNode};
use crate::llm::LocalEngineManager;
use crate::worker::{self, DispatchWorkOrderReq};
use anyhow::{Result, anyhow};
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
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

        let _ = std::fs::remove_dir_all(&dir);
    }
}
