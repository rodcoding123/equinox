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
    /// M20-04: Invalid/oversized entries explicitly reported instead of silently dropped!
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AcquireLeaseReq {
    pub repo_path: String,
    #[serde(default)]
    pub files: Vec<String>,
    /// M19-04: Optional structured verbatim filenames (e.g. Studio Git preview chips) kept intact
    /// without trimming or backslash rewriting.
    #[serde(default)]
    pub literal_files: Vec<String>,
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
    /// Explicit structured message kind: `Note` (default) | `Coordination` | `Handoff`.
    #[serde(default)]
    pub kind: Option<crate::db::AgentMessageKind>,
    /// M34-01: Explicit structured session outcome (`progress` | `blocked` | `succeeded` | `failed`).
    /// Only terminal outcomes (`succeeded` | `failed`) complete active `antigravity_queue` sessions!
    #[serde(default)]
    pub session_outcome: Option<crate::db::AgentMessageOutcome>,
    /// H39-04: Optional Relay collector `claim_token` proving execution ownership when completing
    /// a claimed `antigravity_queue` session via terminal inbox report (`succeeded` | `failed`).
    #[serde(default)]
    pub session_claim_token: Option<String>,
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

fn normalize_repo_key(raw: &str) -> String {
    crate::config::canonical_repo_key(raw)
}

/// L22-02 + L23-02: Probes whether `repo_path` lives on a case-insensitive filesystem (zero disk writes).
pub(crate) fn repo_is_case_insensitive(repo_path: Option<&Path>) -> bool {
    repo_path
        .map(crate::config::path_is_case_insensitive)
        .unwrap_or(cfg!(any(windows, target_os = "macos")))
}

/// M19-04 + L22-02: Preserves leading/trailing whitespace verbatim (so `" a.ts"` never collides with `"a.ts"`),
/// normalizes `\` -> `/` only on Windows, and folds ASCII case ONLY when `case_insensitive` is true
/// (preserving exact literal case identity on case-sensitive filesystems!).
fn normalize_path_key_with_case(raw: &str, case_insensitive: bool) -> String {
    #[cfg(windows)]
    let normalized = raw.replace('\\', "/");
    #[cfg(not(windows))]
    let normalized = raw.to_string();
    let trimmed = normalized
        .trim_start_matches("./")
        .trim_end_matches('/');
    if case_insensitive {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed.to_string()
    }
}

fn is_repo_wide_wildcard(norm: &str) -> bool {
    matches!(norm, "*" | "**" | "**/*" | ".")
}

fn strip_wildcard_prefix(norm: &str) -> (String, bool) {
    if is_repo_wide_wildcard(norm) {
        return (String::new(), true);
    }
    if let Some(idx) = norm.find(|c| c == '*' || c == '?') {
        let prefix = norm[..idx].trim_end_matches('/').to_string();
        (prefix, true)
    } else {
        (norm.to_string(), false)
    }
}

fn trailing_literal_suffix(norm: &str) -> &str {
    match norm.rfind(|c| c == '*' || c == '?') {
        Some(idx) => &norm[idx + 1..],
        None => norm,
    }
}

fn is_path_within(path: &str, prefix: &str) -> bool {
    path == prefix || path.starts_with(&format!("{prefix}/"))
}

fn glob_matches_chars(p: &[char], s: &[char]) -> bool {
    let (mut pi, mut si) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_si: usize = 0;
    let mut star_cross_slash = false;
    while si < s.len() {
        if pi < p.len() && p[pi] == '*' {
            let is_double = pi + 1 < p.len() && p[pi + 1] == '*';
            star_cross_slash = is_double;
            while pi < p.len() && p[pi] == '*' {
                pi += 1;
            }
            if is_double && pi < p.len() && p[pi] == '/' {
                // `**/` can match zero directory segments
                star_pi = Some(pi);
                star_si = si;
                if glob_matches_chars(&p[pi + 1..], &s[si..]) {
                    return true;
                }
            } else {
                star_pi = Some(pi);
                star_si = si;
            }
        } else if pi < p.len() && ((p[pi] == '?' && s[si] != '/') || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if let Some(sp) = star_pi {
            if !star_cross_slash && s[star_si] == '/' {
                return false;
            }
            star_si += 1;
            si = star_si;
            pi = sp;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn glob_matches_path(pattern: &str, path: &str) -> bool {
    if is_repo_wide_wildcard(pattern) {
        return true;
    }
    if !pattern.contains('*') && !pattern.contains('?') {
        return is_path_within(path, pattern);
    }
    // L12-07: Match Unicode scalar values (`char`) so `?` matches 1 full Unicode character (e.g. `é`), not 1 UTF-8 byte!
    let p_chars: Vec<char> = pattern.chars().collect();
    let s_chars: Vec<char> = path.chars().collect();
    glob_matches_chars(&p_chars, &s_chars)
}

fn patterns_overlap_with_case(a: &str, b: &str, case_insensitive: bool) -> bool {
    let ka = normalize_path_key_with_case(a, case_insensitive);
    let kb = normalize_path_key_with_case(b, case_insensitive);
    if ka.is_empty() || kb.is_empty() {
        return false;
    }
    if is_repo_wide_wildcard(&ka) || is_repo_wide_wildcard(&kb) {
        return true;
    }
    if ka == kb || glob_matches_path(&ka, &kb) || glob_matches_path(&kb, &ka) {
        return true;
    }
    let (pa, wa) = strip_wildcard_prefix(&ka);
    let (pb, wb) = strip_wildcard_prefix(&kb);
    // H11-03 + L10-02: Evaluate provably disjoint LITERAL trailing suffixes (after the LAST `*` or `?`)
    // BEFORE the empty-prefix fallback so `*.rs` vs `*.ts` returns `false`, while intersecting `?` patterns
    // such as `src/a?c.rs` vs `src/ab?.rs` or `src/foo*.?s` vs `src/foo*.t?` stay conservative (`true`).
    if wa && wb {
        let suf_a = trailing_literal_suffix(&ka);
        let suf_b = trailing_literal_suffix(&kb);
        if !suf_a.is_empty()
            && !suf_b.is_empty()
            && !suf_a.ends_with(suf_b)
            && !suf_b.ends_with(suf_a)
        {
            return false;
        }
    }
    if (wa && pa.is_empty()) || (wb && pb.is_empty()) {
        return true;
    }
    if wa && wb {
        return pa == pb
            || is_path_within(&pb, &pa)
            || is_path_within(&pa, &pb)
            || pb.starts_with(&pa)
            || pa.starts_with(&pb);
    }
    if pa == pb {
        return true;
    }
    (wa && is_path_within(&pb, &pa)) || (wb && is_path_within(&pa, &pb))
}

#[cfg(test)]
fn patterns_overlap(a: &str, b: &str) -> bool {
    patterns_overlap_with_case(a, b, cfg!(any(windows, target_os = "macos")))
}

/// M20-04 + M21-04 + L22-02: Authoritative literal-aware, filesystem-case-aware lease overlap matcher
/// shared by lease acquisition AND parallel collision detection.
/// Two literal filenames match ONLY on exact normalized identity (never expanding `*`/`?`, and
/// preserving exact case on case-sensitive filesystems!).
pub(crate) fn leases_overlap_with_case(
    a_pat: &str,
    a_literal: bool,
    b_pat: &str,
    b_literal: bool,
    case_insensitive: bool,
) -> bool {
    let ka = normalize_path_key_with_case(a_pat, case_insensitive);
    let kb = normalize_path_key_with_case(b_pat, case_insensitive);
    if ka.is_empty() || kb.is_empty() {
        return false;
    }
    match (a_literal, b_literal) {
        (true, true) => ka == kb,
        (true, false) => glob_matches_path(&kb, &ka),
        (false, true) => glob_matches_path(&ka, &kb),
        (false, false) => patterns_overlap_with_case(a_pat, b_pat, case_insensitive),
    }
}

/// M20-04: Matches Studio's JavaScript `string.length <= 512` (UTF-16 code units!) so Unicode
/// paths up to 512 JS characters (even >512 UTF-8 bytes) are accepted consistently across layers!
fn is_valid_lease_entry(raw: &str) -> bool {
    !raw.is_empty()
        && raw.encode_utf16().count() <= 512
        && !raw.contains('\0')
        && !raw.contains('\r')
        && !raw.contains('\n')
}

pub fn acquire_file_leases(
    db: &Db,
    tx: &broadcast::Sender<String>,
    req: AcquireLeaseReq,
) -> Result<LeaseAcquireResult> {
    // M19-04 + M20-04: Keep `literal_files` (`is_literal = true`) and manual `files` (`is_literal = false`)
    // distinct through database persistence, align UTF-16 length cap with Studio, and explicitly
    // report any rejected entries instead of silently filtering them out!
    let mut cleaned_entries: Vec<(String, bool)> = Vec::new();
    let mut seen_keys: HashSet<(String, bool)> = HashSet::new();
    let mut rejected: Vec<String> = Vec::new();

    for (raw, is_lit) in req
        .literal_files
        .into_iter()
        .map(|s| (s, true))
        .chain(req.files.into_iter().map(|s| (s, false)))
    {
        if !is_valid_lease_entry(&raw) {
            rejected.push(raw);
            continue;
        }
        if seen_keys.insert((raw.clone(), is_lit)) {
            cleaned_entries.push((raw, is_lit));
        }
    }
    if cleaned_entries.is_empty() {
        return Err(anyhow!(
            "Informe ao menos 1 arquivo ou padrão válido em `files` ({} rejeitado(s)).",
            rejected.len()
        ));
    }
    let ttl = req.ttl_mins.unwrap_or(15).clamp(2, 180);
    let now = Utc::now();
    let expires_at = (now + Duration::minutes(ttl)).to_rfc3339();
    let repo_norm = normalize_repo_key(&req.repo_path);
    // H3: When `holder_session` is omitted, mint a distinct per-caller synthetic session ID
    // so two independent callers never silently share one identity and bypass each other's file leases!
    let holder_session = req
        .holder_session
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            format!(
                "{}-anon-{}",
                req.holder_provider,
                &Uuid::new_v4().simple().to_string()[..8]
            )
        });
    let reason = req.reason.unwrap_or_default();

    let candidates: Vec<AgentFileLease> = cleaned_entries
        .into_iter()
        .map(|(f_clean, is_literal)| AgentFileLease {
            id: format!("lse_{}", &Uuid::new_v4().simple().to_string()[..10]),
            repo_path: req.repo_path.clone(),
            file_pattern: f_clean,
            is_literal,
            holder_provider: req.holder_provider.clone(),
            holder_session: holder_session.clone(),
            reason: reason.clone(),
            expires_at: expires_at.clone(),
            created_at: now.to_rfc3339(),
        })
        .collect();

    let holder_prov_cmp = req.holder_provider.clone();
    let holder_sess_cmp = holder_session.clone();
    let case_insensitive = repo_is_case_insensitive(Some(Path::new(&req.repo_path)));
    let (acquired, raw_conflicts) = db.acquire_file_leases_atomic(candidates, |existing, cand| {
        normalize_repo_key(&existing.repo_path) == repo_norm
            && leases_overlap_with_case(
                &existing.file_pattern,
                existing.is_literal,
                &cand.file_pattern,
                cand.is_literal,
                case_insensitive,
            )
            && !(existing.holder_provider.eq_ignore_ascii_case(&holder_prov_cmp)
                && existing.holder_session == holder_sess_cmp)
    })?;

    let conflicts: Vec<LeaseConflict> = raw_conflicts
        .into_iter()
        .map(|(cand, c)| LeaseConflict {
            requested_file: cand.file_pattern,
            held_by_provider: c.holder_provider,
            held_by_session: c.holder_session,
            existing_pattern: c.file_pattern,
            reason: c.reason,
            expires_at: c.expires_at,
        })
        .collect();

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

    Ok(LeaseAcquireResult {
        acquired,
        conflicts,
        rejected,
    })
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
    let norm_kind = req.kind.unwrap_or_default();
    let msg = AgentMessage {
        id: format!("msg_{}", &Uuid::new_v4().simple().to_string()[..10]),
        from_provider: req.from_provider.trim().to_ascii_lowercase(),
        to_provider: req.to_provider.trim().to_ascii_lowercase(),
        project: req.project.unwrap_or_else(|| "global".into()),
        subject: req.subject.trim().to_string(),
        body: req.body.trim().to_string(),
        // M31-04: Normalize `thread_id` ONCE at ingestion so immediate ack & sweep lookups
        // always see the exact same canonical identifier!
        thread_id: req
            .thread_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| format!("thr_{}", &Uuid::new_v4().simple().to_string()[..8])),
        kind: norm_kind,
        session_outcome: req.session_outcome,
        status: "unread".into(),
        created_at: Utc::now().to_rfc3339(),
    };
    db.insert_agent_message(&msg)?;
    // M30-03 + M31-04: Exclude synthetic dispatch/failure/completion notifications from implicit
    // peer acknowledgement so `[Spawn ...]`, `[Falha ...]`, and `[Concluído ...]` NEVER wipe
    // unrelated pending tasks on the same checkout!
    if !crate::master_relay::is_synthetic_dispatch_subject(&msg.subject) {
        // M33-03 + M34-01 + M34-04 + H39-04 + H40-02: Authenticate & complete active claimed
        // `antigravity_queue` sessions FIRST (persisting `execution_verified = 1` on success) BEFORE
        // acknowledging delivered source missions so unauthenticated terminal reports can NEVER
        // consume source missions!
        match db.complete_relay_session_on_verified_reply_with_checkout(
            &msg.from_provider,
            &msg.to_provider,
            &msg.project,
            Some(&msg.id),
            None,
            None,
            None,
            req.session_claim_token.as_deref(),
            false,
            &msg.thread_id,
            msg.session_outcome,
            &format!("Concluído via resposta inbox: {}", msg.subject),
            &msg.created_at,
        ) {
            Ok(true) => {
                let _ = tx.send(
                    json!({"type": "master_relay_updated", "session_id": msg.thread_id}).to_string(),
                );
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(
                    msg_id = %msg.id,
                    thread_id = %msg.thread_id,
                    error = %e,
                    "SQL error completing relay session on peer reply"
                );
            }
        }
        if let Err(e) = db.ack_replied_peer_messages_for_thread_at_with_token(
            &msg.from_provider,
            &msg.to_provider,
            &msg.project,
            Some(&msg.thread_id),
            Some(&msg.created_at),
            Some(&msg.id),
            req.session_claim_token.as_deref(),
        ) {
            tracing::warn!(
                msg_id = %msg.id,
                thread_id = %msg.thread_id,
                error = %e,
                "SQL error acknowledging replied peer messages"
            );
        }
    }
    let _ = db.log_event(
        "agent_mail",
        &msg.from_provider,
        &format!("Inbox {} → {}: {}", msg.from_provider, msg.to_provider, msg.subject),
        &msg.body.chars().take(160).collect::<String>(),
        0,
        0,
    );
    let _ = tx.send(json!({"type": "orchestrator_updated", "data": {"message_id": msg.id}}).to_string());
    crate::master_relay::sync_urgent_inbox_disk_cache(db);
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
        // M31-01: Preserve authoritative checkout path bytes verbatim (never trimming trailing
        // POSIX spaces like `/repos/global ` into `/repos/global`!).
        repo_path: req.repo_path,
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
    if let Ok(resp) = engine
        .chat_loopback_only(&cfg.local_engine, &msgs, None, 0.2, 1200)
        .await
    {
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

/// R3-P1-08: Fail CLOSED when an explicit `repo_path` is provided but does not exist on disk —
/// NEVER silently fall back to global `~/.equinox/notes` where a project-scoped Save or Delete
/// could overwrite or remove a same-named global file!
fn notes_dir_for(repo_path: Option<&str>) -> Result<PathBuf> {
    if let Some(raw) = repo_path.map(str::trim).filter(|s| !s.is_empty()) {
        let p = Path::new(raw);
        if p.is_dir() {
            return Ok(p.join(".equinox").join("notes"));
        }
        return Err(anyhow!("Pasta do repositório não encontrada: {raw}"));
    }
    Ok(EquinoxConfig::home_dir().join("notes"))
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
    let dir = notes_dir_for(repo_path)?;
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
    let dir = notes_dir_for(repo_path)?;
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
    let dir = notes_dir_for(repo_path)?;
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
#[allow(dead_code)]
pub fn build_orchestrator_context_snippet(db: &Db, caller_provider: &str) -> String {
    build_orchestrator_context_snippet_for_repo(db, caller_provider, None)
}

/// H-02: Strict canonical repository identity comparison for File Leases — NEVER falls back to
/// basename matching across distinct absolute paths (`D:\CompanyA\Equinox` != `D:\CompanyB\Equinox`)
/// and preserves case sensitivity on case-sensitive Unix filesystems.
fn lease_repo_matches_filter(lease_repo: &str, filter_raw: &str) -> bool {
    let f_norm = crate::config::normalize_raw_dir_identity(filter_raw);
    let c_norm = crate::config::normalize_raw_dir_identity(lease_repo);
    if f_norm.is_empty() || c_norm.is_empty() {
        return false;
    }
    if f_norm == c_norm {
        return true;
    }
    if let (Some(f_root), Some(c_root)) = (
        crate::config::resolve_git_toplevel_path(Path::new(filter_raw)),
        crate::config::resolve_git_toplevel_path(Path::new(lease_repo)),
    ) {
        let fr = crate::config::normalize_raw_dir_identity(&f_root.to_string_lossy());
        let cr = crate::config::normalize_raw_dir_identity(&c_root.to_string_lossy());
        if !fr.is_empty() && fr == cr {
            return true;
        }
    }
    false
}

/// H-02 + C2-H02: Unambiguous project identity matching for Agent Mail:
/// - `"global"` matches any repo.
/// - Canonical scope keys (`repo:<hash>:<name>`) match strictly against `canonical_repo_scope(filter_raw)`.
/// - Path-like project values (containing `/`, `\`, or `:`) MUST match canonically via `lease_repo_matches_filter`.
/// - Bare single-segment aliases match ONLY when `!basename_is_ambiguous` (i.e. NO other distinct checkout
///   shares the same basename!), preventing `D:/CompanyA/Equinox` <-> `D:/CompanyB/Equinox` cross-leakage!
fn mail_project_matches_filter(
    mail_project: &str,
    filter_raw: &str,
    basename_is_ambiguous: bool,
) -> bool {
    let trimmed = mail_project.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.eq_ignore_ascii_case("global") {
        return true;
    }
    if trimmed.starts_with("repo:") {
        return trimmed == crate::config::canonical_repo_scope(filter_raw);
    }
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains(':') {
        return lease_repo_matches_filter(trimmed, filter_raw);
    }
    if basename_is_ambiguous {
        return false;
    }
    let f_base = Path::new(filter_raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim();
    if f_base.is_empty() {
        return false;
    }
    if repo_is_case_insensitive(Some(Path::new(filter_raw))) {
        trimmed.eq_ignore_ascii_case(f_base)
    } else {
        trimmed == f_base
    }
}

/// Repo-scoped orchestrator context snippet: when `repo_filter` is `Some(path)`, ONLY includes
/// File Leases for that exact canonical repository and paginates unread inbox messages until
/// 4 matching directives are collected (never buried behind 128+ unrelated messages — `C2-L01`!).
pub fn build_orchestrator_context_snippet_for_repo(
    db: &Db,
    caller_provider: &str,
    repo_filter: Option<&str>,
) -> String {
    let filter_trimmed = repo_filter.map(str::trim).filter(|s| !s.is_empty());
    let mut unread = Vec::new();
    if let Some(rf) = filter_trimmed {
        let f_norm = crate::config::normalize_raw_dir_identity(rf);
        let f_base = Path::new(rf)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .trim();
        let ci = repo_is_case_insensitive(Some(Path::new(rf)));
        let ambiguous = db.has_distinct_repos_with_basename(f_base, &f_norm, ci);
        let is_local = caller_provider.eq_ignore_ascii_case("local");
        const MAX_SCAN: usize = 2048;
        let page_size = 64usize;
        let mut offset = 0usize;
        while offset < MAX_SCAN && unread.len() < 4 {
            let page_limit = (MAX_SCAN - offset).min(page_size);
            let page = db
                .list_agent_messages_paged(Some(caller_provider), true, page_limit, offset)
                .unwrap_or_default();
            if page.is_empty() {
                break;
            }
            let page_len = page.len();
            for m in page {
                if !is_local || mail_project_matches_filter(&m.project, rf, ambiguous) {
                    unread.push(m);
                    if unread.len() >= 4 {
                        break;
                    }
                }
            }
            if page_len < page_limit {
                break;
            }
            offset += page_len;
        }
    } else {
        unread = db
            .list_agent_messages(Some(caller_provider), true, 4)
            .unwrap_or_default();
    }
    let mut leases = db.list_active_leases(None).unwrap_or_default();
    if let Some(rf) = filter_trimmed {
        leases.retain(|l| lease_repo_matches_filter(&l.repo_path, rf));
    }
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
                repo_path: "D:/Projects/Equinox".into(),
                files: vec!["src/api.rs".into()],
                literal_files: vec![],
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
                repo_path: "D:\\Projects\\Equinox".into(),
                files: vec!["src/api.rs".into(), "src/other.rs".into()],
                literal_files: vec![],
                holder_provider: "codex".into(),
                holder_session: Some("x1".into()),
                reason: Some("Refactor".into()),
                ttl_mins: Some(10),
            },
        )
        .unwrap();

        // Repo-scoped context snippet MUST exclude leases from unrelated repositories!
        let _ = acquire_file_leases(
            &db,
            &tx,
            AcquireLeaseReq {
                repo_path: "D:/Dev/games/Hearthbar".into(),
                files: vec!["scenes/city.gd".into()],
                literal_files: vec![],
                holder_provider: "codex".into(),
                holder_session: Some("hb1".into()),
                reason: Some("Godot map".into()),
                ttl_mins: Some(15),
            },
        )
        .unwrap();
        let eq_snip = build_orchestrator_context_snippet_for_repo(&db, "local", Some("D:/Projects/Equinox"));
        assert!(eq_snip.contains("src/api.rs"), "Matching repo lease MUST be included!");
        assert!(!eq_snip.contains("scenes/city.gd"), "Unrelated Hearthbar lease MUST be filtered out!");

        // H-02: Identical basename in a DIFFERENT directory (`D:/CompanyB/Equinox`) MUST NOT leak into `D:/Projects/Equinox`!
        let _ = acquire_file_leases(
            &db,
            &tx,
            AcquireLeaseReq {
                repo_path: "D:/CompanyB/Equinox".into(),
                files: vec!["secrets/billing_keys.rs".into()],
                literal_files: vec![],
                holder_provider: "claude".into(),
                holder_session: Some("cb1".into()),
                reason: Some("Confidential billing".into()),
                ttl_mins: Some(15),
            },
        )
        .unwrap();
        let eq_snip_same_base = build_orchestrator_context_snippet_for_repo(&db, "local", Some("D:/Projects/Equinox"));
        assert!(
            !eq_snip_same_base.contains("billing_keys.rs"),
            "H-02: Lease from distinct path with identical basename MUST NOT match!"
        );
        // Path-like mail project from CompanyB/Equinox MUST NOT match Projects/Equinox!
        assert!(!mail_project_matches_filter("D:/CompanyB/Equinox", "D:/Projects/Equinox", true));
        assert!(mail_project_matches_filter("D:/Projects/Equinox", "D:/Projects/Equinox", true));
        assert!(mail_project_matches_filter("global", "D:/Projects/Equinox", true));
        // C2-H02: Bare alias `"Equinox"` MUST NOT match when both `Projects/Equinox` and `CompanyB/Equinox` exist!
        let _ = send_agent_message(
            &db,
            &tx,
            SendAgentMsgReq {
                from_provider: "claude".into(),
                to_provider: "local".into(),
                project: Some("Equinox".into()),
                subject: "AMBIGUOUS_BARE_ALIAS_SECRET".into(),
                body: "Must not leak when two repos share basename Equinox".into(),
                thread_id: None,
                kind: None,
                session_outcome: None,
                session_claim_token: None,
            },
        );
        let ambig_snip = build_orchestrator_context_snippet_for_repo(&db, "local", Some("D:/Projects/Equinox"));
        assert!(
            !ambig_snip.contains("AMBIGUOUS_BARE_ALIAS_SECRET"),
            "C2-H02: Ambiguous bare alias MUST NOT match when two distinct repos share basename!"
        );

        // C2-L01: Relevant directive MUST NOT disappear behind 140 unrelated newer messages!
        let _ = send_agent_message(
            &db,
            &tx,
            SendAgentMsgReq {
                from_provider: "codex".into(),
                to_provider: "local".into(),
                project: Some("D:/Projects/Equinox".into()),
                subject: "CRITICAL_EQUINOX_DIRECTIVE".into(),
                body: "Keep parser strict".into(),
                thread_id: None,
                kind: None,
                session_outcome: None,
                session_claim_token: None,
            },
        );
        for i in 0..140 {
            let _ = send_agent_message(
                &db,
                &tx,
                SendAgentMsgReq {
                    from_provider: "codex".into(),
                    to_provider: "local".into(),
                    project: Some(format!("D:/Other/Noise{i}")),
                    subject: format!("Noise #{i}"),
                    body: "Unrelated project traffic".into(),
                    thread_id: None,
                    kind: None,
                    session_outcome: None,
                    session_claim_token: None,
                },
            );
        }
        let eq_snip_after_noise = build_orchestrator_context_snippet_for_repo(&db, "local", Some("D:/Projects/Equinox"));
        assert!(
            eq_snip_after_noise.contains("CRITICAL_EQUINOX_DIRECTIVE"),
            "C2-L01: Relevant directive MUST survive behind 140 unrelated messages!"
        );
        assert!(
            !eq_snip_after_noise.contains("Noise #139"),
            "H-02: Unrelated project mail MUST be excluded!"
        );

        // H-02 (Cycle 4): Path-qualified mail-only repo `D:/MailOnlyB/SoloRepo` (with ZERO leases,
        // work orders, or known_checkouts!) MUST STILL mark bare alias `"SoloRepo"` ambiguous for `D:/MailOnlyA/SoloRepo`!
        let _ = send_agent_message(
            &db,
            &tx,
            SendAgentMsgReq {
                from_provider: "codex".into(),
                to_provider: "local".into(),
                project: Some("D:/MailOnlyB/SoloRepo".into()),
                subject: "MAIL_ONLY_B_DIRECTIVE".into(),
                body: "Path-qualified directive for B".into(),
                thread_id: None,
                kind: None,
                session_outcome: None,
                session_claim_token: None,
            },
        );
        let _ = send_agent_message(
            &db,
            &tx,
            SendAgentMsgReq {
                from_provider: "codex".into(),
                to_provider: "local".into(),
                project: Some("SoloRepo".into()),
                subject: "BARE_SOLO_ALIAS_LEAK".into(),
                body: "Ambiguous bare alias when MailOnlyB exists in agent_messages".into(),
                thread_id: None,
                kind: None,
                session_outcome: None,
                session_claim_token: None,
            },
        );
        let mail_only_snip =
            build_orchestrator_context_snippet_for_repo(&db, "local", Some("D:/MailOnlyA/SoloRepo"));
        assert!(
            !mail_only_snip.contains("BARE_SOLO_ALIAS_LEAK"),
            "H-02: Path-qualified mail in agent_messages MUST block ambiguous bare alias!"
        );

        // H-02 (Cycle 5): Canonical `repo:<different-hash>:CanonRepo` mail identity MUST ALSO block bare `"CanonRepo"`!
        let _ = send_agent_message(
            &db,
            &tx,
            SendAgentMsgReq {
                from_provider: "codex".into(),
                to_provider: "local".into(),
                project: Some("repo:deadbeef1234:CanonRepo".into()),
                subject: "CANON_B_DIRECTIVE".into(),
                body: "Canonical scope for different repo".into(),
                thread_id: None,
                kind: None,
                session_outcome: None,
                session_claim_token: None,
            },
        );
        let _ = send_agent_message(
            &db,
            &tx,
            SendAgentMsgReq {
                from_provider: "codex".into(),
                to_provider: "local".into(),
                project: Some("CanonRepo".into()),
                subject: "BARE_CANON_ALIAS_LEAK".into(),
                body: "Must not leak into D:/A/CanonRepo".into(),
                thread_id: None,
                kind: None,
                session_outcome: None,
                session_claim_token: None,
            },
        );
        let canon_snip =
            build_orchestrator_context_snippet_for_repo(&db, "local", Some("D:/A/CanonRepo"));
        assert!(
            !canon_snip.contains("BARE_CANON_ALIAS_LEAK"),
            "H-02: Canonical repo:<hash>:<name> mail MUST block ambiguous bare alias!"
        );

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
                repo_path: "D:/Projects/Equinox".into(),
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

// ============================================================================
// 6. LIVE SPATIAL TOPOLOGY + LOCAL GPU FIFO QUEUE SNAPSHOT (v5.6.0)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopologySessionBrief {
    pub id: String,
    pub provider: String,
    pub project: String,
    pub repo_path: Option<String>,
    pub git_branch: Option<String>,
    pub dirty_files_count: usize,
    /// "working" | "needs_attention" | "idle"
    pub state: String,
    /// P1-06: True ONLY when `needs_attention` is genuinely waiting for user reply/approval (NOT heavy/obese context).
    #[serde(default)]
    pub waiting_for_user: bool,
    pub activity_pt: String,
    pub last_active_label: String,
    pub billable_tokens: u64,
    pub model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopologyProviderNode {
    /// "claude" | "codex" | "gemini"
    pub provider: String,
    pub label: String,
    /// "working" | "attention" | "idle"
    pub state: String,
    pub active_count: usize,
    pub attention_count: usize,
    pub current_project: Option<String>,
    pub current_activity_pt: String,
    pub meta_pt: String,
    pub owns_local_job: bool,
    pub sessions: Vec<TopologySessionBrief>,
    // v5.8.0 Live Economics + Weekly Quota + Adaptive Level per Provider Node
    #[serde(default)]
    pub currency: String,
    #[serde(default)]
    pub usd_to_brl: f64,
    #[serde(default)]
    pub monthly_plan_usd: f64,
    #[serde(default)]
    pub tokens_30d: u64,
    #[serde(default)]
    pub api_value_30d_usd: f64,
    #[serde(default)]
    pub roi_multiplier: f64,
    #[serde(default)]
    pub cost_per_1m_usd: f64,
    #[serde(default)]
    pub value_verdict_pt: String,
    #[serde(default)]
    pub weekly_used_pct: u8,
    #[serde(default)]
    pub reset_day_label_pt: String,
    #[serde(default)]
    pub reset_countdown_pt: String,
    #[serde(default)]
    pub weekly_status: String,
    #[serde(default)]
    pub weekly_status_label_pt: String,
    #[serde(default)]
    pub weekly_data_source: String,
    #[serde(default)]
    pub adaptive_level: u8,
    #[serde(default)]
    pub adaptive_probe_level: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalQueueItem {
    pub id: String,
    /// 0 = currently running on GPU; 1..N = waiting in FIFO queue
    pub position: usize,
    /// "running" | "queued"
    pub status: String,
    pub title: String,
    pub project: String,
    pub requested_by: String,
    pub steps_taken: i64,
    pub max_steps: i64,
    pub last_step_pt: String,
    pub elapsed_secs: u64,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentLocalJob {
    pub id: String,
    #[serde(default)]
    pub kind: String,
    pub title: String,
    pub project: String,
    pub requested_by: String,
    pub status: String,
    pub duration_secs: f32,
    pub quality_score: i64,
    pub tokens_saved: i64,
    pub finished_label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MagnitudeTopologyStatus {
    pub installed: bool,
    pub online: bool,
    pub endpoint: String,
    pub dashboard_url: String,
    pub models_count: usize,
    pub models: Vec<String>,
    pub coder_lane_active: bool,
    pub tier_summary: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalGpuTopologyNode {
    pub model: String,
    #[serde(default)]
    pub coder_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coder_model_label: Option<String>,
    #[serde(default)]
    pub dual_lane_active: bool,
    #[serde(default)]
    pub model_placement: crate::config::ModelPlacement,
    #[serde(default)]
    pub magnitude: Option<MagnitudeTopologyStatus>,
    pub engine_status: String,
    pub busy: bool,
    pub arena_running: bool,
    pub arena_status_pt: Option<String>,
    pub arena_percent: u8,
    pub max_concurrent: usize,
    pub running_count: usize,
    pub queued_count: usize,
    pub pressure: String,
    pub pressure_summary_pt: String,
    pub vram_free_mb: Option<u64>,
    pub vram_total_mb: Option<u64>,
    pub ram_free_mb: u64,
    pub ram_total_mb: u64,
    pub running_jobs: Vec<LocalQueueItem>,
    pub queued_jobs: Vec<LocalQueueItem>,
    pub recent_jobs: Vec<RecentLocalJob>,
    pub active_economy: crate::active_economy::ActiveEconomyStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HubTopologyNode {
    pub active_ais: usize,
    pub leases_count: usize,
    pub unread_messages: usize,
    pub pending_handoffs: usize,
    pub notes_count: usize,
    pub memories_count: usize,
    pub tokens_saved_total: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTopologySnapshot {
    pub generated_at: String,
    pub providers: Vec<TopologyProviderNode>,
    pub hub: HubTopologyNode,
    pub local_gpu: LocalGpuTopologyNode,
}

fn short_rel_age(iso: &str) -> String {
    let Ok(dt) = chrono::DateTime::parse_from_rfc3339(iso) else {
        return "recente".into();
    };
    let secs = (Utc::now() - dt.with_timezone(&Utc)).num_seconds().max(0);
    if secs < 60 {
        format!("há {secs}s")
    } else if secs < 3600 {
        format!("há {}m", secs / 60)
    } else if secs < 86400 {
        format!("há {}h", secs / 3600)
    } else {
        format!("há {}d", secs / 86400)
    }
}

/// R2-P1-03 + R3-P2-01: Zero-subprocess live Git HEAD reader supporting standard repos, deeply
/// nested subdirectories (full ancestor walk to filesystem root), and linked worktrees.
/// Fails closed if `repo_path` does not exist (never climbs out of a deleted worktree into a
/// parent repo) or if an encountered `.git` entry is malformed!
fn read_live_git_branch(repo_path: &str) -> Option<String> {
    let trimmed = repo_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let start = std::path::PathBuf::from(trimmed);
    if std::fs::symlink_metadata(&start).is_err() || !start.exists() {
        return None;
    }
    let mut cur = if start.is_file() {
        start.parent()?.to_path_buf()
    } else {
        start
    };
    loop {
        let dot_git = cur.join(".git");
        // R3-P2-01 + R4: Use `symlink_metadata` so even a dangling `.git` symlink stops
        // ancestor traversal cleanly instead of escaping to a parent repository!
        if std::fs::symlink_metadata(&dot_git).is_ok() {
            let head_path = if dot_git.is_dir() {
                dot_git.join("HEAD")
            } else if dot_git.is_file() {
                let ptr = std::fs::read_to_string(&dot_git).ok()?;
                let raw_dir = ptr
                    .lines()
                    .find_map(|l| l.trim().strip_prefix("gitdir:"))?
                    .trim();
                if raw_dir.is_empty() {
                    return None;
                }
                let dir_path = std::path::PathBuf::from(raw_dir);
                let resolved = if dir_path.is_absolute() {
                    dir_path
                } else {
                    cur.join(dir_path)
                };
                if !resolved.is_dir() {
                    return None;
                }
                resolved.join("HEAD")
            } else {
                return None;
            };
            let content = std::fs::read_to_string(head_path).ok()?;
            let first = content.lines().next()?.trim();
            if let Some(branch) = first.strip_prefix("ref: refs/heads/") {
                let b = branch.trim();
                return (!b.is_empty()).then(|| b.to_string());
            }
            if let Some(ref_tail) = first.strip_prefix("ref: ") {
                let b = ref_tail.trim();
                return (!b.is_empty()).then(|| b.to_string());
            }
            if first.len() >= 7 && first.chars().all(|c| c.is_ascii_hexdigit()) {
                return Some(first[..7].to_string());
            }
            return None;
        }
        if !cur.pop() {
            break;
        }
    }
    None
}

fn project_from_repo(repo_path: &str) -> String {
    Path::new(repo_path)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Projeto")
        .to_string()
}

fn norm_provider_tag(raw: &str) -> &'static str {
    let l = raw.to_ascii_lowercase();
    if l.contains("claude") {
        "claude"
    } else if l.contains("codex") {
        "codex"
    } else if l.contains("gemini") || l.contains("antigravity") {
        "gemini"
    } else {
        "local"
    }
}

fn clean_activity_line(raw: &str, max_chars: usize) -> String {
    let flat = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = flat.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let mut s: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

fn parse_secs_from_title(title: &str) -> Option<f32> {
    // Matches "(10.6s)" or "(10s ·"
    for part in title.split('(').skip(1) {
        let token = part
            .split(|c: char| c == ')' || c == ' ' || c == '·')
            .next()
            .unwrap_or("");
        if let Some(num) = token.strip_suffix('s') {
            if let Ok(v) = num.parse::<f32>() {
                if v > 0.0 && v < 600.0 {
                    return Some((v * 10.0).round() / 10.0);
                }
            }
        }
    }
    None
}

fn extract_project_from_event_title(title: &str) -> Option<String> {
    if let Some((_, rest)) = title.split_once("revisou ") {
        let proj = rest.split('(').next().unwrap_or("").trim();
        if !proj.is_empty() {
            return Some(proj.to_string());
        }
    }
    if let Some((_, rest)) = title.split_once(": ") {
        let proj = rest.split('(').next().unwrap_or("").trim();
        if !proj.is_empty() {
            return Some(proj.to_string());
        }
    }
    None
}

/// Builds a live, low-latency (<10ms) snapshot of what every node on the Fluxo topology map is
/// ACTUALLY working on right now, including the exact in-memory FIFO queue for the Local GPU.
/// H18-04: Threads the caller's original `start_epoch` (captured under the same config read lock
/// as `cfg`) through every nested economics and weekly-coordinator computation so an in-flight
/// topology build can NEVER republish stale quota data under a newer epoch.
pub async fn build_live_topology_snapshot_with_epoch(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    start_epoch: u64,
) -> LiveTopologySnapshot {
    let (queue, eng_st) = tokio::join!(
        worker::queue_status(cfg, engine),
        engine.status(&cfg.local_engine),
    );
    let arena_prog = crate::arena::get_progress();

    // Reuse fresh cached Agora snapshot (<1ms) whenever available; fallback to fast blocking build
    let agora_snap: crate::agora::AgoraSnapshot = if let Some(hit) =
        crate::warm_cache::get("agora").filter(|h| !h.stale)
    {
        serde_json::from_value(hit.value).unwrap_or_else(|_| crate::agora::build_agora_snapshot(db, cfg))
    } else {
        let db_c = db.clone();
        let cfg_c = cfg.clone();
        tokio::task::spawn_blocking(move || crate::agora::build_agora_snapshot(&db_c, &cfg_c))
            .await
            .unwrap_or_else(|_| crate::agora::build_agora_snapshot(db, cfg))
    };

    // 1. Build live Local GPU running & queued FIFO lists
    let mut running_jobs: Vec<LocalQueueItem> = Vec::new();
    let mut queued_jobs: Vec<LocalQueueItem> = Vec::new();
    let mut seen_wo_ids: HashSet<String> = HashSet::new();

    let build_queue_item = |wo: &crate::db::WorkOrder, pos: usize, forced_status: &str| -> LocalQueueItem {
        let steps = db.list_work_order_steps(&wo.id).unwrap_or_default();
        let last_step_pt = steps
            .last()
            .map(|st| {
                let txt = if !st.input_summary.trim().is_empty() {
                    &st.input_summary
                } else {
                    &st.output_summary
                };
                clean_activity_line(txt, 76)
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if forced_status == "queued" {
                    format!("Na fila FIFO (#{pos}) aguardando slot livre da GPU")
                } else {
                    "Executando na GPU local…".into()
                }
            });
        let ref_ts = wo.started_at.as_deref().unwrap_or(&wo.created_at);
        let elapsed_secs = chrono::DateTime::parse_from_rfc3339(ref_ts)
            .map(|dt| (Utc::now() - dt.with_timezone(&Utc)).num_seconds().max(0) as u64)
            .unwrap_or(0);
        LocalQueueItem {
            id: wo.id.clone(),
            position: pos,
            status: forced_status.to_string(),
            title: clean_activity_line(&wo.title, 72),
            project: project_from_repo(&wo.repo_path),
            requested_by: wo.requested_by.clone(),
            steps_taken: wo.steps_taken,
            max_steps: wo.max_steps,
            last_step_pt,
            elapsed_secs,
            created_at: wo.created_at.clone(),
        }
    };

    for id in &queue.running_ids {
        if seen_wo_ids.insert(id.clone()) {
            if let Ok(Some(wo)) = db.get_work_order(id) {
                running_jobs.push(build_queue_item(&wo, 0, "running"));
            }
        }
    }
    for (idx, id) in queue.queued_ids.iter().enumerate() {
        if seen_wo_ids.insert(id.clone()) {
            if let Ok(Some(wo)) = db.get_work_order(id) {
                queued_jobs.push(build_queue_item(&wo, idx + 1, "queued"));
            }
        }
    }

    // Also include any live DB work order not yet in memory map (and sweep orphans cleanly!)
    let recent_wos = db.list_work_orders(35).unwrap_or_default();
    let mut unified_recent: Vec<(String, RecentLocalJob)> = Vec::new();
    let mut wo_recent_count = 0usize;
    for mut wo in recent_wos {
        if wo.assigned_engine != "local" {
            continue;
        }
        if wo.status == "running" || wo.status == "queued" {
            if worker::fail_if_stale_orphan(db, &mut wo) {
                continue;
            }
            if seen_wo_ids.insert(wo.id.clone()) {
                if wo.status == "running" {
                    running_jobs.push(build_queue_item(&wo, 0, "running"));
                } else {
                    let pos = queued_jobs.len() + 1;
                    queued_jobs.push(build_queue_item(&wo, pos, "queued"));
                }
            }
        } else if wo_recent_count < 8
            && matches!(wo.status.as_str(), "succeeded" | "applied" | "failed")
        {
            wo_recent_count += 1;
            let fin = wo
                .finished_at
                .as_deref()
                .unwrap_or(&wo.created_at)
                .to_string();
            unified_recent.push((
                fin.clone(),
                RecentLocalJob {
                    id: wo.id.clone(),
                    kind: "work_order".to_string(),
                    title: clean_activity_line(&wo.title, 68),
                    project: project_from_repo(&wo.repo_path),
                    requested_by: wo.requested_by.clone(),
                    status: wo.status.clone(),
                    duration_secs: ((wo.duration_ms as f32 / 1000.0) * 10.0).round() / 10.0,
                    quality_score: wo.quality_score,
                    tokens_saved: crate::db::realized_work_order_tokens_saved(
                        &wo.status,
                        wo.verify_passed,
                        wo.frontier_tokens_saved,
                    ),
                    finished_label: short_rel_age(&fin),
                },
            ));
        }
    }

    // Merge autonomous Local GPU deliveries (Shadow Pre-Review, Test Blueprint, Big-File Dossier, Context Compressor)
    // so every real GPU delivery appears in "Últimas entregas na GPU local" — even across daemon restarts!
    if let Ok(events) = db.list_events(60) {
        let mut auto_count = 0usize;
        for ev in events {
            if auto_count >= 8 {
                break;
            }
            let status_tag = match ev.kind.as_str() {
                "shadow_review" => "pre-review",
                "shadow_test_draft" => "testes",
                "shadow_digest" => "dossiê",
                "context_compress" => "compressor",
                _ => continue,
            };
            auto_count += 1;
            let dur = parse_secs_from_title(&ev.title).unwrap_or(0.0);
            let proj = extract_project_from_event_title(&ev.title)
                .unwrap_or_else(|| "GPU Autônoma".to_string());
            let clean_title = if ev.kind == "context_compress" && !ev.detail.trim().is_empty() {
                clean_activity_line(&format!("{} — {}", ev.title, ev.detail), 72)
            } else {
                clean_activity_line(&ev.title, 72)
            };
            unified_recent.push((
                ev.created_at.clone(),
                RecentLocalJob {
                    id: format!("ev_{}", ev.id),
                    kind: ev.kind.clone(),
                    title: clean_title,
                    project: proj,
                    requested_by: ev.provider.clone(),
                    status: status_tag.to_string(),
                    duration_secs: dur,
                    quality_score: 0,
                    tokens_saved: ev.tokens_saved,
                    finished_label: short_rel_age(&ev.created_at),
                },
            ));
        }
    }

    unified_recent.sort_by(|a, b| b.0.cmp(&a.0));
    let recent_jobs: Vec<RecentLocalJob> = unified_recent
        .into_iter()
        .take(10)
        .map(|(_, item)| item)
        .collect();

    let local_requesters: HashSet<&'static str> = running_jobs
        .iter()
        .chain(queued_jobs.iter())
        .map(|j| norm_provider_tag(&j.requested_by))
        .collect();

    // 2. Map live Agora project summaries & sessions to Claude / Codex / Antigravity nodes
    let is_generic_text = |raw: &str| -> bool {
        let low = raw.trim().to_ascii_lowercase();
        low.is_empty()
            || low == "ativo agora"
            || low.contains("ativo recentemente")
            || low.starts_with("sessão ")
            || low.starts_with("sessao ")
            || low.contains("trabalhando ativamente em")
    };

    let mut sessions_by_provider: HashMap<&'static str, Vec<(i64, TopologySessionBrief)>> =
        HashMap::new();
    for proj in &agora_snap.projects {
        for s in &proj.sessions {
            let pkey = norm_provider_tag(&s.provider);
            let activity = if proj.summarized_by_gpu && !is_generic_text(&proj.headline_pt) {
                clean_activity_line(&proj.headline_pt, 68)
            } else if !is_generic_text(&s.title) {
                clean_activity_line(&s.title, 68)
            } else if !is_generic_text(&proj.headline_pt) {
                clean_activity_line(&proj.headline_pt, 68)
            } else if !is_generic_text(&proj.status_pt) {
                clean_activity_line(&proj.status_pt, 68)
            } else if !is_generic_text(&s.state_reason) {
                clean_activity_line(&s.state_reason, 68)
            } else {
                format!("Trabalhando em {}", proj.project)
            };
            let state = match s.state.as_str() {
                "needs_attention" => "needs_attention",
                "working" | "running" => "working",
                _ => "idle",
            }
            .to_string();
            let reason_low = s.state_reason.to_ascii_lowercase();
            let is_heavy = s.obese
                || reason_low.contains("obesa")
                || reason_low.contains("longa")
                || reason_low.contains("contexto")
                || reason_low.contains("pesada")
                || reason_low.contains("heavy");
            let waiting_for_user = state == "needs_attention" && !is_heavy;
            let session_repo = s.repo_path.clone().or_else(|| proj.repo_path.clone());
            // R2-P1-03: Read live Git HEAD directly from the session's repository (supporting linked
            // worktrees) instead of borrowing stale historical `pending_handoff.git_branch`!
            let live_branch = session_repo.as_deref().and_then(read_live_git_branch);
            sessions_by_provider.entry(pkey).or_default().push((
                s.idle_seconds.max(0),
                TopologySessionBrief {
                    id: s.id.clone(),
                    provider: pkey.to_string(),
                    project: proj.project.clone(),
                    repo_path: session_repo,
                    git_branch: live_branch,
                    dirty_files_count: s.dirty_files_count,
                    state,
                    waiting_for_user,
                    activity_pt: activity,
                    last_active_label: short_rel_age(&s.last_active_at),
                    billable_tokens: s.billable_tokens,
                    model: None,
                },
            ));
        }
    }

    let mut providers = Vec::new();
    let mut active_ais = 0usize;

    // H18-04: Only reuse fresh (`!hit.stale`) warm economics cache and ALWAYS thread `start_epoch`
    // into nested economics + weekly coordinator computations so stale config snapshots can never
    // republish under a newer invalidation epoch.
    let econ_30d: Option<crate::economics::EconomicsReport> =
        crate::warm_cache::get("economics:30")
            .filter(|hit| !hit.stale)
            .and_then(|hit| serde_json::from_value(hit.value).ok())
            .or_else(|| {
                Some(crate::economics::compute_economics_report_cached_with_epoch(
                    db,
                    cfg,
                    30,
                    start_epoch,
                ))
            });
    let weekly_coord = crate::adaptive::compute_weekly_coordinator_with_epoch(db, cfg, start_epoch);

    for (pkey, label, idle_fallback) in [
        ("claude", "Claude", "Livre · pronto p/ arquitetura & revisão"),
        ("codex", "Codex", "Livre · pronto p/ edições pesadas"),
        ("gemini", "Antigravity", "Livre · pronto p/ pesquisa & visual"),
    ] {
        let mut raw_list = sessions_by_provider.remove(pkey).unwrap_or_default();
        // Sort: needs_attention -> working -> idle, then named project first, then most recently active!
        raw_list.sort_by_key(|(idle_s, s)| {
            let st_rank = match s.state.as_str() {
                "needs_attention" => 0,
                "working" => 1,
                _ => 2,
            };
            let generic_proj = if s.project.eq_ignore_ascii_case("sessões gerais") { 1 } else { 0 };
            (st_rank, generic_proj, *idle_s)
        });
        let list: Vec<TopologySessionBrief> = raw_list.into_iter().map(|(_, s)| s).collect();
        let attention_count = list.iter().filter(|s| s.state == "needs_attention").count();
        let working_count = list.iter().filter(|s| s.state == "working").count();
        let active_count = attention_count + working_count;
        if active_count > 0 {
            active_ais += 1;
        }
        let state = if attention_count > 0 {
            "attention"
        } else if working_count > 0 {
            "working"
        } else {
            "idle"
        }
        .to_string();

        let lead = list.first();
        let current_project = lead.map(|s| s.project.clone());
        let current_activity_pt = if let Some(top) = lead {
            if active_count > 0 {
                top.activity_pt.clone()
            } else {
                format!("{} ({})", top.activity_pt, top.last_active_label)
            }
        } else {
            idle_fallback.to_string()
        };

        let meta_pt = if let Some(top) = lead {
            let mut parts = Vec::new();
            if active_count > 1 {
                parts.push(format!("{active_count} sessões ativas"));
            } else if let Some(ref br) = top.git_branch {
                parts.push(br.clone());
            }
            if top.dirty_files_count > 0 {
                parts.push(format!("{} arq.", top.dirty_files_count));
            }
            if parts.is_empty() {
                parts.push(top.last_active_label.clone());
            }
            parts.join(" · ")
        } else {
            "Sem sessão ativa".into()
        };

        let ep = econ_30d
            .as_ref()
            .and_then(|r| r.providers.iter().find(|p| p.provider == pkey));
        let monthly_plan_usd = ep.map(|p| p.monthly_plan_usd).unwrap_or(match pkey {
            "claude" => cfg.economics.claude_monthly_usd,
            "codex" => cfg.economics.codex_monthly_usd,
            _ => cfg.economics.gemini_monthly_usd,
        });
        let tokens_30d = ep.map(|p| p.billable_tokens).unwrap_or(0);
        let api_value_30d_usd = ep.map(|p| p.api_equivalent_usd).unwrap_or(0.0);
        let roi_multiplier = ep
            .map(|p| p.roi_multiplier)
            .unwrap_or_else(|| {
                if monthly_plan_usd > 0.0 {
                    ((api_value_30d_usd / monthly_plan_usd) * 10.0).round() / 10.0
                } else {
                    0.0
                }
            });
        let cost_per_1m_usd = if tokens_30d > 0 && monthly_plan_usd > 0.0 {
            ((monthly_plan_usd / (tokens_30d as f64 / 1_000_000.0)) * 100.0).round() / 100.0
        } else {
            0.0
        };
        let value_verdict_pt = if monthly_plan_usd <= 0.0 {
            "Grátis".to_string()
        } else if roi_multiplier >= 2.0 {
            "Excelente ROI".to_string()
        } else if roi_multiplier >= 1.0 {
            "Se paga".to_string()
        } else if tokens_30d == 0 {
            "Sem uso 30d".to_string()
        } else {
            "Subutilizado".to_string()
        };
        let wp = weekly_coord.providers.iter().find(|w| w.provider == pkey);
        let allow = crate::adaptive::effective_allowance_for(db, cfg, pkey);

        providers.push(TopologyProviderNode {
            provider: pkey.to_string(),
            label: label.to_string(),
            state,
            active_count,
            attention_count,
            current_project,
            current_activity_pt,
            meta_pt,
            owns_local_job: local_requesters.contains(pkey),
            sessions: list,
            currency: cfg.economics.currency.clone(),
            usd_to_brl: cfg.economics.usd_to_brl,
            monthly_plan_usd,
            tokens_30d,
            api_value_30d_usd,
            roi_multiplier,
            cost_per_1m_usd,
            value_verdict_pt,
            weekly_used_pct: wp.map(|w| w.weekly_used_pct).unwrap_or(0),
            reset_day_label_pt: wp.map(|w| w.reset_day_label_pt.clone()).unwrap_or_default(),
            reset_countdown_pt: wp.map(|w| w.reset_countdown_pt.clone()).unwrap_or_default(),
            weekly_status: wp.map(|w| w.status.clone()).unwrap_or_else(|| "on_pace".into()),
            weekly_status_label_pt: wp.map(|w| w.status_label_pt.clone()).unwrap_or_default(),
            weekly_data_source: wp
                .map(|w| w.data_source.clone())
                .unwrap_or_else(|| "estimated_api".into()),
            adaptive_level: allow.effective_level,
            adaptive_probe_level: allow.probe_level,
        });
    }

    // 3. Hub summary counts
    let leases_count = db.list_active_leases(None).map(|v| v.len()).unwrap_or(0);
    let unread_messages = db
        .list_agent_messages(None, true, 50)
        .map(|v| v.len())
        .unwrap_or(0);
    let pending_handoffs = db
        .list_session_handoffs(None, None, 50)
        .map(|v| v.into_iter().filter(|h| h.status != "completed").count())
        .unwrap_or(0);
    let notes_count = list_project_notes(None).map(|v| v.len()).unwrap_or(0);
    let stats = db.meridian_stats().ok();

    let model_name = if !eng_st.active_model.trim().is_empty() {
        eng_st.active_model.clone()
    } else if !cfg.local_engine.model.trim().is_empty() {
        cfg.local_engine.model.clone()
    } else {
        "GPU Local".into()
    };

    let coder_cfg = cfg.local_engine.for_coder_role();
    let coder_model_opt = if cfg.local_engine.is_dual_lane_active() {
        Some(coder_cfg.model.clone())
    } else {
        None
    };
    let coder_model_label = coder_model_opt.as_deref().and_then(|cm| {
        crate::config::resolve_magnitude_model_label(cm).filter(|lbl| lbl != cm)
    });
    let model_placement = cfg.estimated_model_placement(queue.vram_total_mb);
    // C11-M04: Reuse the single credential-qualified Magnitude lookup shared with status/setup/catalog!
    let (mag_backend, mag_endpoint) = crate::llm::LocalEngineManager::find_magnitude_backend_for_config(
        &eng_st.discovered_backends,
        &cfg.local_engine,
    );
    let mag_online = mag_backend.map(|b| b.online).unwrap_or(false);
    let mag_installed = crate::setup::is_magnitude_binary_installed();
    let mag_coder_active = crate::config::LocalEngineConfig::is_magnitude_endpoint(&coder_cfg.endpoint);
    let mag_hw = if mag_installed || mag_online {
        crate::config::probe_magnitude_hardware_cached_async().await
    } else {
        None
    };
    // C2-L03: Derive dashboard URL from the validated discovered Magnitude endpoint origin!
    let mag_dashboard_url = crate::llm::endpoint_origin_base(&mag_endpoint)
        .unwrap_or_else(|| "http://127.0.0.1:10100".to_string());
    let mag_models = if mag_online {
        mag_backend.map(|b| b.models.clone()).unwrap_or_default()
    } else {
        Vec::new()
    };
    let magnitude_status = Some(MagnitudeTopologyStatus {
        installed: mag_installed,
        online: mag_online,
        endpoint: mag_endpoint,
        dashboard_url: mag_dashboard_url,
        models_count: mag_models.len(),
        models: mag_models,
        coder_lane_active: mag_coder_active,
        tier_summary: mag_hw.map(|h| h.tier_summary),
    });

    let active_economy = crate::active_economy::get_status(cfg);
    let running_count = running_jobs.len().max(queue.running_count);
    let queued_count = queued_jobs.len().max(queue.queued_count);
    let busy = running_count > 0 || queued_count > 0 || arena_prog.running || active_economy.running_shadow;

    LiveTopologySnapshot {
        generated_at: Utc::now().to_rfc3339(),
        providers,
        hub: HubTopologyNode {
            active_ais,
            leases_count,
            unread_messages,
            pending_handoffs,
            notes_count,
            memories_count: stats.as_ref().map(|s| s.memory_count as usize).unwrap_or(0),
            tokens_saved_total: stats.as_ref().map(|s| s.frontier_tokens_saved).unwrap_or(0),
        },
        local_gpu: LocalGpuTopologyNode {
            model: model_name,
            coder_model: coder_model_opt,
            coder_model_label,
            dual_lane_active: cfg.local_engine.is_dual_lane_active(),
            model_placement,
            magnitude: magnitude_status,
            engine_status: eng_st.status,
            busy,
            arena_running: arena_prog.running,
            arena_status_pt: if arena_prog.running {
                Some(arena_prog.status_pt)
            } else {
                None
            },
            arena_percent: arena_prog.percent,
            max_concurrent: queue.max_concurrent,
            running_count,
            queued_count,
            pressure: queue.pressure,
            pressure_summary_pt: queue.summary_pt,
            vram_free_mb: queue.vram_free_mb,
            vram_total_mb: queue.vram_total_mb,
            ram_free_mb: queue.ram_free_mb,
            ram_total_mb: queue.ram_total_mb,
            running_jobs,
            queued_jobs,
            recent_jobs,
            active_economy,
        },
    }
}

#[cfg(test)]
mod lease_wildcard_tests {
    use super::*;

    #[test]
    fn wildcard_patterns_enforce_true_overlap_and_segment_boundaries() {
        // Codex H3: Repo-wide wildcards `*` / `**` MUST overlap every file and wildcard!
        assert!(patterns_overlap("*", "src/main.rs"));
        assert!(patterns_overlap("src/main.rs", "*"));
        assert!(patterns_overlap("*", "*"));
        assert!(patterns_overlap("**", "web/src/App.tsx"));
        // Directory wildcards respect path-segment boundaries
        assert!(patterns_overlap("src/*", "src/worker.rs"));
        assert!(patterns_overlap("src/**", "src/nested/file.rs"));
        assert!(!patterns_overlap("src/*", "src2/worker.rs"));
        // Codex H3 Cycle 9: Filename-prefix globs (`src/foo*.rs` vs `src/foobar.rs`) MUST overlap!
        assert!(patterns_overlap("src/foo*.rs", "src/foobar.rs"));
        assert!(patterns_overlap("src/foobar.rs", "src/foo*.rs"));
        assert!(!patterns_overlap("src/foo*.rs", "src/barfoo.rs"));
        assert!(!patterns_overlap("src/foo*.rs", "src/foo*.ts"));
        // Codex H10-04 + L10-02 + H11-03 Cycle 12:
        assert!(!patterns_overlap("*.rs", "*.ts"));
        assert!(patterns_overlap("src/foo*.?s", "src/foo*.t?"));
        assert!(patterns_overlap("src/a?c.rs", "src/ab?.rs"));
        assert!(!patterns_overlap("src/a?c.rs", "src/xy?.rs"));
        assert!(!patterns_overlap("src/a?c.rs", "src/a?c.ts"));
        // Exact files respect boundaries (no prefix false-positive on `app.ts` vs `app.ts.bak`)
        assert!(patterns_overlap("src/app.ts", "./src/app.ts"));
        assert!(!patterns_overlap("src/app.ts", "src/app.ts.bak"));
        // Empty patterns never match
        assert!(!patterns_overlap("", "src/main.rs"));

        // M19-04: Verbatim whitespace-bearing filenames remain distinct from trimmed cousins
        assert!(!patterns_overlap(" a.ts", "a.ts"));
        assert!(patterns_overlap(" a.ts", " a.ts"));
        assert!(patterns_overlap("*", " a.ts"));

        // Verify `acquire_file_leases` persists `" a.ts"` verbatim without trimming or colliding with `"a.ts"`
        let tmp_dir = std::env::temp_dir().join(format!("eq_c20_lease_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let db = Db::open(&tmp_dir.join("leases.db")).unwrap();
        let (tx, _rx) = broadcast::channel(8);
        let r1 = acquire_file_leases(
            &db,
            &tx,
            AcquireLeaseReq {
                repo_path: tmp_dir.to_string_lossy().to_string(),
                files: vec![" a.ts".into()],
                literal_files: vec![],
                holder_provider: "claude".into(),
                holder_session: Some("s1".into()),
                reason: None,
                ttl_mins: Some(10),
            },
        )
        .unwrap();
        assert_eq!(r1.acquired.len(), 1);
        assert_eq!(r1.acquired[0].file_pattern, " a.ts");
        let r2 = acquire_file_leases(
            &db,
            &tx,
            AcquireLeaseReq {
                repo_path: tmp_dir.to_string_lossy().to_string(),
                files: vec!["a.ts".into()],
                literal_files: vec![],
                holder_provider: "codex".into(),
                holder_session: Some("s2".into()),
                reason: None,
                ttl_mins: Some(10),
            },
        )
        .unwrap();
        assert_eq!(r2.acquired.len(), 1);
        assert!(r2.conflicts.is_empty(), "`a.ts` must NOT falsely collide with ` a.ts`");
        let r3 = acquire_file_leases(
            &db,
            &tx,
            AcquireLeaseReq {
                repo_path: tmp_dir.to_string_lossy().to_string(),
                files: vec![" a.ts".into()],
                literal_files: vec![],
                holder_provider: "codex".into(),
                holder_session: Some("s2".into()),
                reason: None,
                ttl_mins: Some(10),
            },
        )
        .unwrap();
        assert_eq!(r3.conflicts.len(), 1, "Exact ` a.ts` MUST conflict across providers");

        // M20-04: Persisted `is_literal` prevents literal `*`/`?` filenames from acting as globs,
        // aligns 512 UTF-16 code units across Studio & Rust (accepting 305-char / 605-byte Unicode),
        // and explicitly reports rejected entries instead of silently dropping them!
        let r_lit_q = acquire_file_leases(
            &db,
            &tx,
            AcquireLeaseReq {
                repo_path: tmp_dir.to_string_lossy().to_string(),
                files: vec![],
                literal_files: vec!["a?c.rs".into(), "*".into()],
                holder_provider: "claude".into(),
                holder_session: Some("s1".into()),
                reason: None,
                ttl_mins: Some(10),
            },
        )
        .unwrap();
        assert_eq!(r_lit_q.acquired.len(), 2);
        assert!(r_lit_q.acquired.iter().all(|l| l.is_literal));

        let unicode_305 = format!("{}.ts", "a/é".repeat(100)); // 303 chars, >400 bytes
        assert!(unicode_305.encode_utf16().count() <= 512);
        let unicode_605_bytes = format!("{}.ts", "éé/".repeat(101)); // 306 UTF-16 units, 508+ UTF-8 bytes
        let unicode_over_512_bytes = format!("{}.ts", "é".repeat(302)); // 305 UTF-16 units, 607 UTF-8 bytes!
        assert!(unicode_over_512_bytes.len() > 512 && unicode_over_512_bytes.encode_utf16().count() <= 512);

        let r_lit_other = acquire_file_leases(
            &db,
            &tx,
            AcquireLeaseReq {
                repo_path: tmp_dir.to_string_lossy().to_string(),
                files: vec!["bad\nentry.ts".into()],
                literal_files: vec!["abc.rs".into(), unicode_over_512_bytes.clone()],
                holder_provider: "codex".into(),
                holder_session: Some("s2".into()),
                reason: None,
                ttl_mins: Some(10),
            },
        )
        .unwrap();
        assert!(
            r_lit_other.conflicts.is_empty(),
            "Literal `a?c.rs` and literal `*` MUST NOT falsely conflict with `abc.rs` or Unicode literal!"
        );
        assert_eq!(r_lit_other.acquired.len(), 2);
        assert_eq!(r_lit_other.rejected, vec!["bad\nentry.ts".to_string()]);
        let _ = (unicode_305, unicode_605_bytes);

        // Manual glob `*` DOES still conflict against literal leases!
        let r_glob_star = acquire_file_leases(
            &db,
            &tx,
            AcquireLeaseReq {
                repo_path: tmp_dir.to_string_lossy().to_string(),
                files: vec!["*".into()],
                literal_files: vec![],
                holder_provider: "gemini".into(),
                holder_session: Some("s3".into()),
                reason: None,
                ttl_mins: Some(10),
            },
        )
        .unwrap();
        assert_eq!(r_glob_star.conflicts.len(), 1, "Manual glob `*` must still conflict with literal leases");

        // L22-02: Preserve exact literal case identity on case-sensitive filesystems (`A.ts` != `a.ts`),
        // while keeping case-insensitive matching when `case_insensitive = true`.
        assert!(
            !leases_overlap_with_case("src/A.ts", true, "src/a.ts", true, false),
            "Case-sensitive literal lease for `src/A.ts` MUST NOT cover distinct `src/a.ts`!"
        );
        assert!(
            leases_overlap_with_case("src/A.ts", true, "src/A.ts", true, false),
            "Case-sensitive literal lease must still match identical case `src/A.ts`"
        );
        assert!(
            !leases_overlap_with_case("src/A*.ts", false, "src/app.ts", true, false),
            "Case-sensitive glob `src/A*.ts` must not match lowercase `src/app.ts`"
        );
        assert!(
            leases_overlap_with_case("src/A.ts", true, "src/a.ts", true, true),
            "Case-insensitive filesystem must treat `src/A.ts` and `src/a.ts` as overlapping"
        );

        drop(db);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn read_live_git_branch_fails_closed_on_malformed_git_boundary() {
        let base = std::env::temp_dir().join(format!("equinox_git_boundary_{}", Uuid::new_v4()));
        let parent_git = base.join(".git");
        let child = base.join("sub_broken");
        std::fs::create_dir_all(&parent_git).unwrap();
        std::fs::write(parent_git.join("HEAD"), "ref: refs/heads/parent-main\n").unwrap();
        std::fs::create_dir_all(&child).unwrap();
        // Empty `gitdir:` MUST stop traversal and return None instead of escaping to `parent-main`!
        std::fs::write(child.join(".git"), "gitdir:   \n").unwrap();

        assert_eq!(read_live_git_branch(&base.to_string_lossy()).as_deref(), Some("parent-main"));
        assert_eq!(read_live_git_branch(&child.to_string_lossy()), None);
        assert_eq!(
            read_live_git_branch(&base.join("does_not_exist").to_string_lossy()),
            None
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
