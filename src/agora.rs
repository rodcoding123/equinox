use crate::config::EquinoxConfig;
use crate::db::{Db, ReviewCard, SessionHandoff, SessionSummaryRow, WorkOrder};
use crate::insights::{self, AttentionAgentItem, QuotaRadarItem};
use crate::llm::LocalEngineManager;
use crate::mcp_gateway;
use crate::wiki;
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgoraBlocker {
    pub id: String,
    /// "collision" | "needs_you" | "review"
    pub kind: String,
    pub project: String,
    #[serde(default)]
    pub project_key: Option<String>,
    pub title_pt: String,
    #[serde(default)]
    pub title_en: String,
    pub detail_pt: String,
    #[serde(default)]
    pub detail_en: String,
    pub action_label: String,
    pub repo_path: Option<String>,
    pub ref_id: Option<String>,
    /// M16-07 + M24-03: Strictly real dirty-file paths for collision blockers (never diagnostic prose!).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files_preview: Vec<String>,
    /// M24-03: True when Git status discovery failed in 1+ participating session.
    #[serde(default)]
    pub git_status_unavailable: bool,
    /// M24-03: True when active coordination (mission, messages, or leases) was recorded.
    #[serde(default)]
    pub coordination_recorded: bool,
    /// L25-02: True when active file lease(s) exist on this repo but do not cover all dirty files.
    #[serde(default)]
    pub partial_lease_coverage: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderLanePulse {
    /// "claude" | "codex" | "gemini" | "local"
    pub provider: String,
    pub label: String,
    /// "attention" | "working" | "review" | "idle" | "none"
    pub state: String,
    pub session_count: usize,
    pub status_pt: String,
    pub detail_pt: String,
    #[serde(default)]
    pub detail_en: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectPulse {
    /// Canonical identity key (normalized repo path or project key) — prevents same-name repo collisions!
    pub project_key: String,
    pub project: String,
    pub repo_path: Option<String>,
    pub providers: Vec<String>,
    pub provider_lanes: Vec<ProviderLanePulse>,
    pub session_count: usize,
    /// "attention" | "working" | "handoff" | "calm"
    pub state: String,
    pub state_label_pt: String,
    pub headline_pt: String,
    #[serde(default)]
    pub headline_en: String,
    pub status_pt: String,
    pub summarized_by_gpu: bool,
    pub dirty_files_count: usize,
    pub has_collision: bool,
    #[serde(default)]
    pub coordinated_by_equinox: bool,
    pub has_obese_session: bool,
    /// Estimated peak accumulated-usage intensity (0..=100) across active sessions; see `peak_session_tokens` for exact billable total.
    #[serde(default)]
    pub context_health_pct: u8,
    /// Peak accumulated billable tokens across active sessions on this project (distinct from exact live context-window occupancy).
    #[serde(default)]
    pub peak_session_tokens: u64,
    pub wiki_exists: bool,
    pub last_active_label: String,
    pub raw_sig: String,
    /// Internal backend-only context for GPU summarization (omitted from HTTP JSON to keep /api/agora < 20 KB)
    #[serde(skip_serializing, default)]
    pub raw_context_for_gpu: String,
    pub pending_handoff: Option<SessionHandoff>,
    pub latest_review: Option<ReviewCard>,
    pub sessions: Vec<AttentionAgentItem>,
    pub recent_deliveries: Vec<WorkOrder>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgoraSnapshot {
    pub generated_at: String,
    pub pulse_headline_pt: String,
    pub recommended_ai_pt: String,
    pub tokens_saved_total: i64,
    pub active_projects_count: usize,
    pub blockers: Vec<AgoraBlocker>,
    pub projects: Vec<ProjectPulse>,
    pub quotas: Vec<QuotaRadarItem>,
    pub coolest_provider: String,
    #[serde(default)]
    pub coolest_provider_id: String,
    pub gateway_servers_count: usize,
    pub gateway_recoverable_tokens: i64,
    pub context_mode_blobs: i64,
    pub context_mode_tokens_saved: i64,
    pub needs_gpu_summary: bool,
}

/// Instant (<50ms) Executive Project-First snapshot for the `Agora` page.
/// Never surfaces raw truncated system prompts or 1,000-char English handoff dumps:
/// reuses cached local-GPU human summaries and clean deterministic fallbacks.
pub fn build_agora_snapshot(db: &Db, cfg: &EquinoxConfig) -> AgoraSnapshot {
    let radar = insights::compute_attention_radar(db);
    let quota = insights::compute_quota_radar(db, cfg);
    let stats = db.meridian_stats().unwrap_or(crate::db::MeridianStats {
        total_work_orders: 0,
        local_succeeded: 0,
        escalated_count: 0,
        total_task_runs: 0,
        t0_t1_runs: 0,
        t2_t3_runs: 0,
        local_tokens_used: 0,
        frontier_tokens_saved: 0,
        local_offload_ratio: 0.0,
        memory_count: 0,
        active_tasks: 0,
    });
    let handoffs: Vec<SessionHandoff> = db
        .list_session_handoffs(None, None, 20)
        .unwrap_or_default()
        .into_iter()
        .filter(|h| h.status != "completed")
        .collect();
    let unresolved_reviews = db.list_unresolved_review_cards(100).unwrap_or_default();
    let recent_reviews = db.list_review_cards(None, 30).unwrap_or_default();
    let cutoff_24h = (Utc::now() - Duration::hours(24)).to_rfc3339();
    let deliveries: Vec<WorkOrder> = db
        .list_work_orders(30)
        .unwrap_or_default()
        .into_iter()
        .filter(|w| {
            (w.status == "succeeded" || w.status == "applied" || w.status == "running")
                && w.created_at >= cutoff_24h
        })
        .collect();
    let gw = mcp_gateway::get_gateway_overview(db).ok();
    let (ctx_blobs, ctx_saved) = db.context_blob_stats().unwrap_or((0, 0));

    // Group everything by project key (case-insensitive canonical bucket)
    struct Bucket {
        display_name: String,
        repo_path: Option<String>,
        sessions: Vec<AttentionAgentItem>,
        handoff: Option<SessionHandoff>,
        review: Option<ReviewCard>,
        deliveries: Vec<WorkOrder>,
        has_collision: bool,
        coordinated_by_equinox: bool,
    }

    let mut buckets: BTreeMap<String, Bucket> = BTreeMap::new();
    // H16-04: Share the exact same `canonical_repo_key` checkout identity used by collision radar!
    fn canonical_bucket_key(raw_name: &str, repo: Option<&str>) -> (String, String) {
        let clean = normalize_project_name(raw_name, repo);
        let key = repo
            .map(crate::config::canonical_repo_key)
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| clean.to_ascii_lowercase());
        (key, clean)
    }

    fn ensure_bucket<'a>(
        buckets: &'a mut BTreeMap<String, Bucket>,
        raw_name: &str,
        repo: Option<String>,
    ) -> &'a mut Bucket {
        let (key, clean) = canonical_bucket_key(raw_name, repo.as_deref());
        let entry = buckets.entry(key).or_insert_with(|| Bucket {
            display_name: clean,
            repo_path: repo.clone(),
            sessions: vec![],
            handoff: None,
            review: None,
            deliveries: vec![],
            has_collision: false,
            coordinated_by_equinox: false,
        });
        if entry.repo_path.is_none() && repo.is_some() {
            entry.repo_path = repo;
        }
        entry
    }

    for mut ag in radar.agents {
        let repo = ag.repo_path.clone();
        // Keep payload lightweight (<20 KB): scrub raw XML/JSON titles & trim long reasons
        ag.title = sanitize_session_title(&ag.title, &ag.provider, &ag.project);
        if ag.state_reason.chars().count() > 100 {
            ag.state_reason = format!("{}…", ag.state_reason.chars().take(100).collect::<String>());
        }
        let b = ensure_bucket(&mut buckets, &ag.project, repo);
        b.sessions.push(ag);
    }
    for col in &radar.collisions {
        let b = ensure_bucket(&mut buckets, &col.project, Some(col.repo_path.clone()));
        b.has_collision = true;
    }
    let coordinated_set: std::collections::HashSet<String> =
        radar.coordinated_repos.iter().cloned().collect();
    for mut hf in handoffs {
        // Strip heavy resume_prompt / git_diff_stat blobs from /api/agora (fetched live via handoffClaim!)
        hf.resume_prompt = String::new();
        hf.git_diff_stat = None;
        if hf.completed_summary.chars().count() > 220 {
            hf.completed_summary = format!("{}…", hf.completed_summary.chars().take(220).collect::<String>());
        }
        if hf.pending_next_steps.chars().count() > 360 {
            hf.pending_next_steps = format!("{}…", hf.pending_next_steps.chars().take(360).collect::<String>());
        }
        hf.touched_files.truncate(8);
        let b = ensure_bucket(&mut buckets, &hf.project, Some(hf.repo_path.clone()));
        if b.handoff.is_none() {
            b.handoff = Some(hf);
        }
    }
    // H7: Unresolved non-safe reviews ALWAYS take precedence over newer safe cards (zero hidden blockers!)
    for rv in unresolved_reviews {
        let b = ensure_bucket(&mut buckets, &rv.project, Some(rv.repo_path.clone()));
        if b.review.is_none() {
            b.review = Some(rv);
        }
    }
    for rv in recent_reviews {
        let b = ensure_bucket(&mut buckets, &rv.project, Some(rv.repo_path.clone()));
        if b.review.is_none() {
            b.review = Some(rv);
        }
    }
    for wo in deliveries {
        let proj = std::path::Path::new(&wo.repo_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Projeto")
            .to_string();
        let b = ensure_bucket(&mut buckets, &proj, Some(wo.repo_path.clone()));
        if b.deliveries.len() < 3 {
            // Strip heavy git_diff / spec / verify_output blobs so /api/agora stays lightweight (<20 KB)
            let mut slim = wo;
            slim.git_diff = None;
            slim.verify_output = None;
            slim.spec = String::new();
            b.deliveries.push(slim);
        }
    }

    // Build ProjectPulse cards with cached GPU summaries (or crisp sanitized fallback)
    let mut projects: Vec<ProjectPulse> = Vec::new();
    let mut needs_gpu_summary = false;

    for (key, mut b) in buckets {
        // Hide generic "Sessões gerais" if it has no running/attention work and other named projects exist
        if key == "sessões gerais" && b.sessions.iter().all(|s| s.state == "ready") && b.handoff.is_none() {
            continue;
        }
        // H16-04: Never suppress an active collision already emitted by `radar.collisions`!
        if coordinated_set.contains(&key) && !b.has_collision {
            b.coordinated_by_equinox = true;
        }

        let mut providers: Vec<String> = Vec::new();
        for s in &b.sessions {
            let lbl = provider_label(&s.provider).to_string();
            if !providers.contains(&lbl) {
                providers.push(lbl);
            }
        }
        if providers.is_empty() {
            if let Some(ref hf) = b.handoff {
                providers.push(provider_label(&hf.source_provider).to_string());
            } else if let Some(wo) = b.deliveries.first() {
                providers.push(provider_label(&wo.assigned_engine).to_string());
            }
        }

        let has_unresolved_review = b
            .review
            .as_ref()
            .map(|r| !r.approved && r.verdict != "safe")
            .unwrap_or(false);
        let needs_att = b.has_collision
            || has_unresolved_review
            || b.sessions.iter().any(|s| s.state == "needs_attention");
        let is_working = b.sessions.iter().any(|s| s.state == "working")
            || b.deliveries.iter().any(|w| w.status == "running");
        let has_handoff = b.handoff.is_some();

        let (state, state_label_pt) = if needs_att {
            (
                "attention",
                if b.has_collision {
                    "Conflito potencial"
                } else if has_unresolved_review {
                    "Revisão pendente"
                } else {
                    "Precisa de você"
                },
            )
        } else if is_working {
            ("working", "Em andamento")
        } else if has_handoff {
            ("handoff", "Bastão pronto")
        } else {
            ("calm", "Atualizado")
        };

        let dirty_files_count = b
            .sessions
            .iter()
            .map(|s| s.dirty_files_count)
            .max()
            .unwrap_or(0);
        let has_obese_session = b.sessions.iter().any(|s| s.obese);
        let peak_session_tokens = b
            .sessions
            .iter()
            .map(|s| s.billable_tokens)
            .max()
            .unwrap_or(0);
        // Context-Rot scale: 200k billable tokens = 100%, obese sessions floor at >=70%
        let mut context_health_pct = ((peak_session_tokens as f64 / 200_000.0) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u8;
        if has_obese_session && context_health_pct < 70 {
            context_health_pct = 70;
        }
        let min_idle_secs = b
            .sessions
            .iter()
            .map(|s| s.idle_seconds)
            .min()
            .unwrap_or(0);
        let last_active_label = fmt_idle_label(min_idle_secs, is_working);

        let raw_sig = format!(
            "{}|{}|{}|{}",
            b.sessions.len(),
            b.sessions.first().map(|s| s.last_active_at.as_str()).unwrap_or(""),
            b.handoff.as_ref().map(|h| h.updated_at.as_str()).unwrap_or(""),
            b.deliveries.first().map(|w| w.id.as_str()).unwrap_or("")
        );

        let raw_context_for_gpu = build_raw_project_context(&b.display_name, &b.sessions, b.handoff.as_ref(), &b.deliveries);
        let cache_key = format!("proj:{key}");
        let cached = db.get_session_summary(&cache_key).ok().flatten();

        let (headline_pt, status_pt, summarized_by_gpu) = match cached {
            Some(row) if row.source_sig == raw_sig && !row.human_title.trim().is_empty() => {
                (row.human_title, row.human_status, row.model_used != "deterministic")
            }
            _ => {
                needs_gpu_summary = true;
                let (h, st) = deterministic_human_summary(&b.display_name, &b.sessions, b.handoff.as_ref(), &b.deliveries);
                (h, st, false)
            }
        };

        let has_wiki = b
            .repo_path
            .as_deref()
            .map(wiki::wiki_exists)
            .unwrap_or(false);

        // Build 4 deterministic parallel provider lanes (Claude | Codex | Antigravity | GPU Local)
        let provider_lanes: Vec<ProviderLanePulse> = [
            ("claude", "Claude"),
            ("codex", "Codex"),
            ("gemini", "Antigravity"),
            ("local", "GPU Local"),
        ]
        .iter()
        .map(|(pid, label)| {
            if *pid == "local" {
                let running = b.deliveries.iter().filter(|w| w.status == "running").count();
                let ok_recent = b
                    .deliveries
                    .iter()
                    .filter(|w| w.status == "succeeded" || w.status == "applied")
                    .count();
                if running > 0 {
                    let title = b
                        .deliveries
                        .iter()
                        .find(|w| w.status == "running")
                        .map(|w| clean_short_line(&w.title, 48))
                        .unwrap_or_else(|| "Executando fatia".into());
                    ProviderLanePulse {
                        provider: "local".into(),
                        label: (*label).into(),
                        state: "working".into(),
                        session_count: running,
                        status_pt: if running > 1 {
                            format!("Rodando +{running}")
                        } else {
                            "Rodando".into()
                        },
                        detail_pt: title.clone(),
                        detail_en: title,
                    }
                } else if ok_recent > 0 {
                    ProviderLanePulse {
                        provider: "local".into(),
                        label: (*label).into(),
                        state: "idle".into(),
                        session_count: ok_recent,
                        status_pt: if ok_recent == 1 {
                            "1 entregue".into()
                        } else {
                            format!("{ok_recent} entregues")
                        },
                        detail_pt: "Pronta ($0)".into(),
                        detail_en: "Ready (no API fees)".into(),
                    }
                } else {
                    ProviderLanePulse {
                        provider: "local".into(),
                        label: (*label).into(),
                        state: "none".into(),
                        session_count: 0,
                        status_pt: "—".into(),
                        detail_pt: "Livre".into(),
                        detail_en: "Idle".into(),
                    }
                }
            } else {
                let matching: Vec<&AttentionAgentItem> = b
                    .sessions
                    .iter()
                    .filter(|s| s.provider.eq_ignore_ascii_case(pid))
                    .collect();
                let count = matching.len();
                if count == 0 {
                    let is_reviewer = b
                        .review
                        .as_ref()
                        .map(|r| !r.approved && r.reviewer_engine.contains(pid))
                        .unwrap_or(false);
                    if is_reviewer {
                        ProviderLanePulse {
                            provider: (*pid).into(),
                            label: (*label).into(),
                            state: "review".into(),
                            session_count: 1,
                            status_pt: "Revisou".into(),
                            detail_pt: "Parecer pendente".into(),
                            detail_en: "Review pending".into(),
                        }
                    } else {
                        ProviderLanePulse {
                            provider: (*pid).into(),
                            label: (*label).into(),
                            state: "none".into(),
                            session_count: 0,
                            status_pt: "—".into(),
                            detail_pt: "".into(),
                            detail_en: "".into(),
                        }
                    }
                } else {
                    let has_att = matching.iter().any(|s| s.state == "needs_attention");
                    let has_work = matching.iter().any(|s| s.state == "working");
                    let suffix = if count > 1 { format!(" +{count}") } else { String::new() };
                    let (lane_state, status_pt) = if b.has_collision && (has_work || has_att) {
                        ("attention", format!("Conflito{suffix}"))
                    } else if has_att {
                        ("attention", format!("Aguardando{suffix}"))
                    } else if has_work {
                        ("working", format!("Trabalhando{suffix}"))
                    } else {
                        ("idle", format!("Pronto{suffix}"))
                    };
                    let detail = matching
                        .first()
                        .map(|s| clean_short_line(&s.state_reason, 48))
                        .unwrap_or_default();
                    let detail_en = matching
                        .first()
                        .map(|s| {
                            let raw = if s.state_reason_en.trim().is_empty() {
                                &s.state_reason
                            } else {
                                &s.state_reason_en
                            };
                            clean_short_line(raw, 48)
                        })
                        .unwrap_or_default();
                    ProviderLanePulse {
                        provider: (*pid).into(),
                        label: (*label).into(),
                        state: lane_state.into(),
                        session_count: count,
                        status_pt,
                        detail_pt: detail,
                        detail_en,
                    }
                }
            }
        })
        .collect();

        let headline_en = {
            if b.has_collision {
                "Concurrent edits active".to_string()
            } else if has_unresolved_review {
                "Pending adversarial review".to_string()
            } else if b.sessions.iter().any(|s| s.state == "needs_attention") {
                "Waiting for your input".to_string()
            } else if is_working {
                let working_sessions: Vec<&AttentionAgentItem> =
                    b.sessions.iter().filter(|s| s.state == "working").collect();
                let active_n = working_sessions.len().max(1);
                let clean_active_title = working_sessions
                    .first()
                    .map(|s| s.title.trim())
                    .filter(|t| !t.is_empty() && !looks_like_raw_prompt(t));
                if let Some(title) = clean_active_title {
                    clean_short_line(title, 72)
                } else if active_n == 1 {
                    let prov = working_sessions
                        .first()
                        .map(|s| provider_label(&s.provider))
                        .unwrap_or("AI");
                    format!("{prov} working")
                } else {
                    format!("{active_n} AIs working in parallel")
                }
            } else if has_handoff {
                "Handoff ready to resume".to_string()
            } else if !b.deliveries.is_empty() {
                let d_n = b.deliveries.len();
                let first_meaningful = b
                    .deliveries
                    .first()
                    .map(|w| w.title.trim())
                    .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("Offloaded Task"));
                if let Some(title) = first_meaningful {
                    clean_short_line(title, 72)
                } else {
                    format!(
                        "{d_n} recent local GPU {}",
                        if d_n == 1 { "delivery" } else { "deliveries" }
                    )
                }
            } else {
                let s_n = b.sessions.len().max(1);
                format!(
                    "Synced and calm · {s_n} recent {}",
                    if s_n == 1 { "session" } else { "sessions" }
                )
            }
        };

        projects.push(ProjectPulse {
            project_key: key,
            project: b.display_name,
            repo_path: b.repo_path,
            providers,
            provider_lanes,
            session_count: b.sessions.len(),
            state: state.to_string(),
            state_label_pt: state_label_pt.to_string(),
            headline_pt,
            headline_en,
            status_pt,
            summarized_by_gpu,
            dirty_files_count,
            has_collision: b.has_collision,
            coordinated_by_equinox: b.coordinated_by_equinox,
            has_obese_session,
            context_health_pct,
            peak_session_tokens,
            wiki_exists: has_wiki,
            last_active_label,
            raw_sig,
            raw_context_for_gpu,
            pending_handoff: b.handoff,
            latest_review: b.review,
            sessions: b.sessions,
            recent_deliveries: b.deliveries,
        });
    }

    // Priority order: attention -> working -> handoff -> calm
    // Compute blockers across ALL projects BEFORE any display slicing (zero hidden blockers!).
    projects.sort_by_key(|p| match p.state.as_str() {
        "attention" => 0,
        "working" => 1,
        "handoff" => 2,
        _ => 3,
    });

    // Build focused Actionable Blockers (ONLY genuine issues requiring human attention)
    let mut blockers: Vec<AgoraBlocker> = Vec::new();
    for col in &radar.collisions {
        let title_pt = if col.providers.len() > 1 {
            format!("{} mexendo juntas em {}", col.providers.join(" e "), col.project)
        } else {
            let who = col.providers.first().map(|s| provider_label(s)).unwrap_or("IA");
            format!("{} sessões de {} ativas em {}", col.session_count.max(2), who, col.project)
        };
        let title_en = if col.providers.len() > 1 {
            format!("{} editing {} concurrently", col.providers.join(" and "), col.project)
        } else {
            let who = col.providers.first().map(|s| provider_label(s)).unwrap_or("AI");
            format!("{} {} sessions active in {}", col.session_count.max(2), who, col.project)
        };
        let preview = if col.dirty_files_preview.is_empty() {
            "alterações abertas no mesmo repositório".to_string()
        } else {
            col.dirty_files_preview.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
        };
        let preview_en = if col.dirty_files_preview.is_empty() {
            "uncommitted changes in the same repository".to_string()
        } else {
            col.dirty_files_preview.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
        };
        let (detail_pt, detail_en) = if col.git_status_unavailable {
            if col.coordination_recorded {
                if col.dirty_files_preview.is_empty() {
                    (
                        "Status do Git indisponível em 1+ sessão — coordenação ativa registrada, mas alterações concorrentes não puderam ser verificadas.".to_string(),
                        "Git status unavailable in 1+ session — active coordination recorded, but concurrent edits could not be verified.".to_string(),
                    )
                } else {
                    (
                        format!("Status do Git indisponível em 1+ sessão (coordenação ativa registrada) — verifique e reserve arquivos ({preview})."),
                        format!("Git status unavailable in 1+ session (active coordination recorded) — verify and lease files ({preview_en})."),
                    )
                }
            } else if col.dirty_files_preview.is_empty() {
                (
                    "Status do Git indisponível em 1+ sessão — verifique alterações concorrentes e reserve os arquivos.".to_string(),
                    "Git status unavailable in 1+ session — verify concurrent edits and lease files.".to_string(),
                )
            } else {
                (
                    format!("Status do Git indisponível em 1+ sessão — verifique alterações concorrentes ({preview})."),
                    format!("Git status unavailable in 1+ session — verify concurrent edits ({preview_en})."),
                )
            }
        } else if col.partial_lease_coverage {
            (
                format!("Cobertura de travas incompleta — reserve os arquivos restantes para evitar sobrescrita ({preview})."),
                format!("File lease coverage is incomplete — lease the remaining files to avoid overwrites ({preview_en})."),
            )
        } else {
            (
                format!("Reserve os arquivos para evitar sobrescrita ({preview})."),
                format!("Lease files to avoid conflicting overwrites ({preview_en})."),
            )
        };
        let (col_key, _) = canonical_bucket_key(&col.project, Some(&col.repo_path));
        blockers.push(AgoraBlocker {
            id: format!("col:{col_key}"),
            kind: "collision".to_string(),
            project: col.project.clone(),
            project_key: Some(col_key),
            title_pt,
            title_en,
            detail_pt,
            detail_en,
            action_label: "Proteger arquivos".to_string(),
            repo_path: Some(col.repo_path.clone()),
            ref_id: None,
            files_preview: col.dirty_files_preview.clone(),
            git_status_unavailable: col.git_status_unavailable,
            coordination_recorded: col.coordination_recorded,
            partial_lease_coverage: col.partial_lease_coverage,
        });
    }
    for p in &projects {
        for s in p.sessions.iter().filter(|s| s.state == "needs_attention") {
            let reason_clean = clean_short_line(&s.state_reason, 110);
            let reason_en_clean = clean_short_line(
                if s.state_reason_en.trim().is_empty() {
                    &s.state_reason
                } else {
                    &s.state_reason_en
                },
                110,
            );
            blockers.push(AgoraBlocker {
                id: format!("att:{}", s.id),
                kind: "needs_you".to_string(),
                project: p.project.clone(),
                project_key: Some(p.project_key.clone()),
                title_pt: format!("{} aguarda sua resposta em {}", provider_label(&s.provider), p.project),
                title_en: format!("{} is waiting for your input in {}", provider_label(&s.provider), p.project),
                detail_pt: reason_clean,
                detail_en: reason_en_clean,
                action_label: "Inspecionar".to_string(),
                repo_path: p.repo_path.clone(),
                ref_id: Some(s.id.clone()),
                files_preview: Vec::new(),
                git_status_unavailable: false,
                coordination_recorded: false,
                partial_lease_coverage: false,
            });
        }
        if let Some(ref rv) = p.latest_review {
            if !rv.approved && rv.verdict != "safe" {
                blockers.push(AgoraBlocker {
                    id: format!("rev:{}", rv.id),
                    kind: "review".to_string(),
                    project: p.project.clone(),
                    project_key: Some(p.project_key.clone()),
                    title_pt: format!("Revisão pendente em {}: {}", p.project, rv.headline_pt),
                    title_en: format!(
                        "Pending review in {} ({} {}, verdict: {})",
                        p.project,
                        rv.files_changed,
                        if rv.files_changed == 1 { "file" } else { "files" },
                        rv.verdict
                    ),
                    detail_pt: rv
                        .risks_pt
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "Verifique os pontos apontados antes de commitar.".into()),
                    detail_en: {
                        let r_n = rv.risks_pt.len().max(1);
                        format!(
                            "{r_n} flagged {} to verify before committing.",
                            if r_n == 1 { "risk" } else { "risks" }
                        )
                    },
                    action_label: "Revisar em 10s".to_string(),
                    repo_path: p.repo_path.clone(),
                    ref_id: Some(rv.id.clone()),
                    files_preview: Vec::new(),
                    git_status_unavailable: false,
                    coordination_recorded: false,
                    partial_lease_coverage: false,
                });
            }
        }
    }

    // Keep ALL active/attention/handoff projects, cap only deep idle tail at 24 total
    let active_count = projects.iter().filter(|p| p.state != "calm").count();
    let keep_limit = active_count.max(24);
    projects.truncate(keep_limit);

    let working_projects = projects.iter().filter(|p| p.state == "working").count();
    let pulse_headline_pt = if !blockers.is_empty() {
        if blockers.len() == 1 {
            "1 ponto precisa da sua atenção".to_string()
        } else {
            format!("{} pontos precisam da sua atenção", blockers.len())
        }
    } else if working_projects > 0 {
        if working_projects == 1 {
            "1 projeto em andamento · tudo fluindo".to_string()
        } else {
            format!("{working_projects} projetos em andamento · tudo fluindo")
        }
    } else if !projects.is_empty() {
        format!("{} projetos sincronizados · tudo calmo", projects.len())
    } else {
        "Tudo calmo · pronto para começar".to_string()
    };

    let recommended_ai_pt =
        crate::profile_advisor::build_agora_profile_hint(db, cfg, &quota.coolest_provider);

    AgoraSnapshot {
        generated_at: Utc::now().to_rfc3339(),
        pulse_headline_pt,
        recommended_ai_pt,
        tokens_saved_total: stats.frontier_tokens_saved,
        active_projects_count: projects.len(),
        blockers,
        projects,
        quotas: quota.items,
        coolest_provider: quota.coolest_provider,
        coolest_provider_id: quota.coolest_provider_id,
        gateway_servers_count: gw.as_ref().map(|g| g.total_servers).unwrap_or(0),
        gateway_recoverable_tokens: gw.as_ref().map(|g| g.potential_additional_savings).unwrap_or(0),
        context_mode_blobs: ctx_blobs,
        context_mode_tokens_saved: ctx_saved,
        needs_gpu_summary,
    }
}

/// Runs ONE fast batch call on the free local GPU (`qwen3.5:9b`, `think=false`, ~2-4s total)
/// to synthesize crisp 5-8 word Portuguese titles + 1-line human statuses for every uncached
/// project card on `Agora`, then returns the refreshed snapshot.
pub async fn summarize_agora_with_gpu(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
) -> AgoraSnapshot {
    let db_c = db.clone();
    let cfg_c = cfg.clone();
    let snap = tokio::task::spawn_blocking(move || build_agora_snapshot(&db_c, &cfg_c))
        .await
        .unwrap_or_else(|_| build_agora_snapshot(db, cfg));

    let targets: Vec<&ProjectPulse> = snap
        .projects
        .iter()
        .filter(|p| !p.summarized_by_gpu && !p.raw_context_for_gpu.trim().is_empty())
        .take(6)
        .collect();

    if targets.is_empty() {
        return snap;
    }

    let mut batch_prompt = String::from(
        "Você é o assistente executivo do Equinox. Transforme o contexto técnico bruto de cada projeto abaixo em UM resumo humano calmo em português do Brasil (zero jargão, zero prompt copiado, zero inglês cru).\nResponda APENAS JSON válido usando EXATAMENTE a chave `key` fornecida para cada projeto:\n{\"projects\":{\"<key>\":{\"title\":\"título humano curto (5-9 palavras)\",\"status\":\"1 frase curta do estado atual (<= 95 chars)\"}}}\n\nProjetos:\n",
    );
    for p in &targets {
        batch_prompt.push_str(&format!(
            "\n### key={} (projeto: {})\n{}\n",
            p.project_key,
            p.project,
            p.raw_context_for_gpu.chars().take(420).collect::<String>()
        ));
    }

    let msgs = vec![
        json!({"role": "system", "content": "Responda apenas JSON estrito em português do Brasil natural, conciso e humano."}),
        json!({"role": "user", "content": batch_prompt}),
    ];

    // F-H01 + R11: Enforce strict loopback-only BEFORE any `/api/ps` residency probe,
    // never evict warm Magnitude, AND never trigger a cold start!
    let is_loopback = LocalEngineManager::is_loopback_endpoint(&cfg.local_engine.endpoint);
    let defer_gpu = !is_loopback || engine.should_defer_background_ollama().await;
    let aux_resident = if defer_gpu {
        false
    } else {
        engine.is_model_resident(&cfg.local_engine).await
    };
    if let Ok(resp) = if !is_loopback || defer_gpu || !aux_resident {
        Err(anyhow::anyhow!("skipped: local model not already resident on loopback"))
    } else {
        engine
            .chat_loopback_only(&cfg.local_engine, &msgs, None, 0.15, 520)
            .await
    } {
        if let Some(parsed) = parse_json(&resp.content) {
            if let Some(map) = parsed.get("projects").and_then(|v| v.as_object()) {
                let now = Utc::now().to_rfc3339();
                for p in &targets {
                    // Match canonically by `project_key` first so identically named repos NEVER collide!
                    let hit = map
                        .get(&p.project_key)
                        .or_else(|| {
                            map.iter()
                                .find(|(k, _)| k.eq_ignore_ascii_case(&p.project_key))
                                .map(|(_, v)| v)
                        })
                        .or_else(|| {
                            // Only fall back to display name when it is unique in this batch
                            let same_name_count = targets
                                .iter()
                                .filter(|other| other.project.eq_ignore_ascii_case(&p.project))
                                .count();
                            if same_name_count == 1 {
                                map.get(&p.project).or_else(|| {
                                    map.iter()
                                        .find(|(k, _)| k.eq_ignore_ascii_case(&p.project))
                                        .map(|(_, v)| v)
                                })
                            } else {
                                None
                            }
                        });
                    if let Some(obj) = hit {
                        let title = obj
                            .get("title")
                            .and_then(|x| x.as_str())
                            .map(str::trim)
                            .unwrap_or("");
                        let status = obj
                            .get("status")
                            .and_then(|x| x.as_str())
                            .map(str::trim)
                            .unwrap_or("");
                        if !title.is_empty() {
                            let _ = db.upsert_session_summary(&SessionSummaryRow {
                                cache_key: format!("proj:{}", p.project_key),
                                source_sig: p.raw_sig.clone(),
                                human_title: clean_short_line(title, 82),
                                human_status: if status.is_empty() {
                                    p.status_pt.clone()
                                } else {
                                    clean_short_line(status, 110)
                                },
                                model_used: resp.model.clone(),
                                updated_at: now.clone(),
                            });
                        }
                    }
                }
            }
        }
    }

    let db_c2 = db.clone();
    let cfg_c2 = cfg.clone();
    tokio::task::spawn_blocking(move || build_agora_snapshot(&db_c2, &cfg_c2))
        .await
        .unwrap_or_else(|_| build_agora_snapshot(db, cfg))
}

fn normalize_project_name(raw: &str, repo: Option<&str>) -> String {
    crate::config::human_project_name(raw, repo)
}

fn build_raw_project_context(
    project: &str,
    sessions: &[AttentionAgentItem],
    handoff: Option<&SessionHandoff>,
    deliveries: &[WorkOrder],
) -> String {
    let mut parts = Vec::new();
    for s in sessions.iter().take(2) {
        parts.push(format!(
            "Sessão {} ({}): {}",
            provider_label(&s.provider),
            s.state,
            s.title.chars().take(180).collect::<String>()
        ));
    }
    if let Some(h) = handoff {
        parts.push(format!(
            "Bastão ({} -> {}): {} | Próximo: {}",
            h.source_provider,
            h.target_provider,
            h.title.chars().take(120).collect::<String>(),
            h.pending_next_steps.chars().take(180).collect::<String>()
        ));
    }
    if let Some(w) = deliveries.first() {
        parts.push(format!("Entrega recente: {} ({})", w.title, w.status));
    }
    if parts.is_empty() {
        format!("Projeto {project}")
    } else {
        parts.join("\n")
    }
}

/// Deterministic clean humanizer: scrubs ugly raw system prompts ("Você é o Diretor Técnico...",
/// "Read docs/HANDOFF_...", "Eu queria fazer um software...") BEFORE GPU summary arrives.
pub fn deterministic_human_summary(
    project: &str,
    sessions: &[AttentionAgentItem],
    handoff: Option<&SessionHandoff>,
    deliveries: &[WorkOrder],
) -> (String, String) {
    if let Some(h) = handoff {
        let clean_title = h
            .title
            .trim()
            .trim_start_matches("Passagem de Bastão:")
            .trim_start_matches("Handoff:")
            .trim();
        let title = if clean_title.is_empty() || looks_like_raw_prompt(clean_title) {
            format!("Retomada pronta para {}", provider_label(&h.target_provider))
        } else {
            clean_short_line(clean_title, 76)
        };
        let status = format!(
            "Bastão deixado por {} · clique para ver detalhes e copiar retomada.",
            provider_label(&h.source_provider)
        );
        return (title, status);
    }

    if let Some(wo) = deliveries.first() {
        if !wo.title.trim().is_empty() {
            let status = if wo.status == "running" {
                "Executando etapa na GPU local agora.".to_string()
            } else {
                "Entrega concluída recentemente — clique para revisar o diff.".to_string()
            };
            return (clean_short_line(&wo.title, 76), status);
        }
    }

    if let Some(s) = sessions.first() {
        let candidate = s.title.trim();
        let headline = if candidate.is_empty()
            || candidate.starts_with("Sessão ")
            || looks_like_raw_prompt(candidate)
        {
            if s.dirty_files_count > 0 {
                format!(
                    "Desenvolvimento ativo em {} ({} arquivo{} alterado{})",
                    project,
                    s.dirty_files_count,
                    if s.dirty_files_count == 1 { "" } else { "s" },
                    if s.dirty_files_count == 1 { "" } else { "s" }
                )
            } else if s.state == "working" {
                format!("{} trabalhando ativamente em {}", provider_label(&s.provider), project)
            } else {
                format!("Última sessão de {} concluída em {}", provider_label(&s.provider), project)
            }
        } else {
            clean_short_line(candidate, 76)
        };
        let status = if s.state == "working" {
            format!("{} ativo agora · clique para inspecionar.", provider_label(&s.provider))
        } else {
            clean_short_line(&s.state_reason, 90)
        };
        return (headline, status);
    }

    (
        format!("Projeto {project} pronto"),
        "Nenhuma pendência aberta.".to_string(),
    )
}

fn looks_like_raw_prompt(s: &str) -> bool {
    let l = s.trim().to_ascii_lowercase();
    l.starts_with("você é o ")
        || l.starts_with("voce e o ")
        || l.starts_with("you are ")
        || l.starts_with("eu queria ")
        || l.starts_with("quero que voce ")
        || l.starts_with("quero que você ")
        || l.starts_with("recentemente fiz ")
        || l.starts_with("read docs/")
        || l.starts_with("continue ")
        || l.starts_with('<')
        || l.contains("<heartbeat")
        || l.contains("<automation_id")
        || l.contains("<system")
        || l.contains("<context")
        || l.contains("```")
        || l.contains("**")
        || s.len() > 95
}

fn sanitize_session_title(raw: &str, provider: &str, project: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return format!("Sessão {} ({project})", provider_label(provider));
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with('<')
        || lower.contains("<heartbeat")
        || lower.contains("<automation_id")
        || lower.contains("<system")
    {
        return format!("Automação {} ({project})", provider_label(provider));
    }
    if lower.starts_with('{')
        && (lower.contains("\"risk_level\"")
            || lower.contains("\"user_authorization\"")
            || lower.contains("\"outcome\""))
    {
        return format!("Sessão {} ({project})", provider_label(provider));
    }
    clean_short_line(trimmed, 110)
}

fn strip_inline_xml_tags(s: &str) -> String {
    const SYSTEM_TAGS: &[&str] = &[
        "heartbeat",
        "automation_id",
        "system",
        "context",
        "decision",
        "prompt",
        "instruction",
        "metadata",
    ];
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '<' {
            let mut j = i + 1;
            if j < chars.len() && chars[j] == '/' {
                j += 1;
            }
            let name_start = j;
            while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            let tag_name: String = chars[name_start..j].iter().collect::<String>().to_ascii_lowercase();
            if SYSTEM_TAGS.contains(&tag_name.as_str()) {
                if let Some(rel_end) = chars[j..].iter().position(|&c| c == '>') {
                    out.push(' ');
                    i = j + rel_end + 1;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn clean_short_line(s: &str, max_chars: usize) -> String {
    let stripped = strip_inline_xml_tags(s);
    let flat: String = stripped
        .replace(['\r', '\n', '\t'], " ")
        .replace("**", "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if flat.chars().count() <= max_chars {
        flat
    } else {
        let cut: String = flat.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{}…", cut.trim_end())
    }
}

fn fmt_idle_label(secs: i64, is_working: bool) -> String {
    if is_working || secs < 90 {
        return "agora".to_string();
    }
    let mins = (secs / 60).max(1);
    if mins < 60 {
        format!("há {mins}m")
    } else {
        format!("há {}h", mins / 60)
    }
}

fn provider_label(p: &str) -> &'static str {
    match p.to_ascii_lowercase().as_str() {
        "claude" => "Claude",
        "codex" => "Codex",
        "gemini" | "antigravity" => "Antigravity",
        "local" => "GPU Local",
        "any" => "qualquer IA",
        _ => "IA",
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

    #[test]
    fn raw_system_prompts_are_scrubbed_into_clean_human_summaries() {
        let ag = AttentionAgentItem {
            id: "s1".into(),
            provider: "gemini".into(),
            project: "GameEngine".into(),
            repo_path: Some("D:/Projects/GameEngine".into()),
            title: "Você é o Diretor Técnico e Arquiteto de um spin-off tático RTS fotorrealista do projeto **GameEngine** construído em **Unreal Engine 5**...".into(),
            state: "working".into(),
            state_reason: "Ativo agora".into(),
            state_reason_en: "Active now".into(),
            billable_tokens: 50000,
            obese: false,
            dirty_files_count: 4,
            last_active_at: Utc::now().to_rfc3339(),
            idle_seconds: 10,
        };
        let (headline, _) = deterministic_human_summary("GameEngine", &[ag], None, &[]);
        assert!(!headline.contains("Diretor Técnico"));
        assert!(headline.contains("GameEngine"));

        let hb = AttentionAgentItem {
            id: "s2".into(),
            provider: "codex".into(),
            project: "DIVISA".into(),
            repo_path: Some("D:/Dev/games/Hearthbar".into()),
            title: "<heartbeat> <automation_id>23554326-0abc</automation_id> </heartbeat>".into(),
            state: "working".into(),
            state_reason: "Ativo <heartbeat>agora</heartbeat>".into(),
            state_reason_en: "Active now".into(),
            billable_tokens: 1000,
            obese: false,
            dirty_files_count: 1,
            last_active_at: Utc::now().to_rfc3339(),
            idle_seconds: 5,
        };
        let (hb_head, hb_status) = deterministic_human_summary("DIVISA", &[hb], None, &[]);
        assert!(!hb_head.contains("<heartbeat"));
        assert!(hb_head.contains("DIVISA"));
        assert!(!hb_status.contains("<heartbeat"));
        assert_eq!(
            sanitize_session_title("<heartbeat> <automation_id>23554326-0</automation_id>", "codex", "DIVISA"),
            "Automação Codex (DIVISA)"
        );
        assert_eq!(
            sanitize_session_title(r#"{"risk_level":"low","user_authorization":"high","outcome":"allow"}"#, "codex", "App"),
            "Sessão Codex (App)"
        );
        assert_eq!(clean_short_line("Fix x < 10 boundary", 80), "Fix x < 10 boundary");
        assert_eq!(clean_short_line("Refactor Vec<String> parser", 80), "Refactor Vec<String> parser");
        assert_eq!(clean_short_line("Run <heartbeat>ok</heartbeat> now", 80), "Run ok now");
        assert!(headline.contains("4 arquivos"));
    }
}
