use crate::config::EquinoxConfig;
use crate::db::Db;
use crate::insights;
use crate::llm::LocalEngineManager;
use crate::notify;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OmbroItem {
    pub id: String,
    pub provider: String,
    pub project: String,
    /// "needs_you" | "running" | "ready" | "inbox" | "lease"
    pub state: String,
    pub title: String,
    #[serde(default)]
    pub title_en: String,
    pub detail: String,
    #[serde(default)]
    pub detail_en: String,
    pub age_label: String,
    #[serde(default)]
    pub age_label_en: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OmbroSnapshot {
    pub generated_at: String,
    /// "calm" | "working" | "attention"
    pub mood: String,
    pub headline_pt: String,
    #[serde(default)]
    pub headline_en: String,
    pub suggested_next_pt: String,
    #[serde(default)]
    pub suggested_next_en: String,
    pub needs_you_count: usize,
    pub running_count: usize,
    pub ready_count: usize,
    pub unread_inbox_count: usize,
    pub active_leases_count: usize,
    pub coolest_provider: String,
    pub used_local_gpu: bool,
    pub model_used: Option<String>,
    pub items: Vec<OmbroItem>,
}

fn notified_keys() -> &'static Mutex<HashSet<String>> {
    static KEYS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    KEYS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn cached_gpu_line() -> &'static Mutex<Option<(chrono::DateTime<Utc>, String, String, String)>> {
    static CACHE: OnceLock<Mutex<Option<(chrono::DateTime<Utc>, String, String, String)>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn fmt_age_secs(secs: i64) -> String {
    let mins = (secs.max(0) / 60) as u64;
    if mins < 1 {
        "agora".to_string()
    } else if mins < 60 {
        format!("{mins}m")
    } else {
        format!("{}h", mins / 60)
    }
}

fn fmt_age_secs_en(secs: i64) -> String {
    let mins = (secs.max(0) / 60) as u64;
    if mins < 1 {
        "now".to_string()
    } else if mins < 60 {
        format!("{mins}m")
    } else {
        format!("{}h", mins / 60)
    }
}

pub async fn build_ombro_snapshot(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    use_local_gpu: bool,
) -> OmbroSnapshot {
    let db_c = db.clone();
    let cfg_c = cfg.clone();
    let (radar, quota, leases, unread_msgs, recent_wos) = tokio::task::spawn_blocking(move || {
        let radar = insights::compute_attention_radar(&db_c);
        let quota = insights::compute_quota_radar(&db_c, &cfg_c);
        let leases = db_c.list_active_leases(None).unwrap_or_default();
        let unread_msgs = db_c.list_agent_messages(None, true, 12).unwrap_or_default();
        let recent_wos = db_c.list_work_orders(6).unwrap_or_default();
        (radar, quota, leases, unread_msgs, recent_wos)
    })
    .await
    .unwrap_or_else(|_| {
        (
            insights::AttentionRadar {
                updated_at: Utc::now().to_rfc3339(),
                needs_attention_count: 0,
                working_count: 0,
                ready_count: 0,
                active_work_orders: 0,
                collisions: vec![],
                coordinated_repos: vec![],
                agents: vec![],
            },
            insights::QuotaRadarReport {
                updated_at: Utc::now().to_rfc3339(),
                items: vec![],
                coolest_provider: "Codex".into(),
                coolest_provider_id: "codex".into(),
                advice_pt: String::new(),
            },
            vec![],
            vec![],
            vec![],
        )
    });

    let mut items: Vec<OmbroItem> = Vec::new();
    for s in radar.agents.iter().take(6) {
        let mapped_state = match s.state.as_str() {
            "needs_attention" => "needs_you",
            "working" => "running",
            _ => "ready",
        };
        let detail = if !s.state_reason.trim().is_empty() {
            s.state_reason.clone()
        } else {
            s.title.clone()
        };
        let detail_en = if !s.state_reason_en.trim().is_empty() {
            s.state_reason_en.clone()
        } else {
            s.title.clone()
        };
        let proj_en = if s.project == "Sessões gerais" {
            "General sessions"
        } else {
            s.project.as_str()
        };
        items.push(OmbroItem {
            id: format!("sess:{}", s.id),
            provider: s.provider.clone(),
            project: s.project.clone(),
            state: mapped_state.to_string(),
            title: format!("{} · {}", provider_label(&s.provider), s.project),
            title_en: format!("{} · {proj_en}", provider_label(&s.provider)),
            detail,
            detail_en,
            age_label: fmt_age_secs(s.idle_seconds),
            age_label_en: fmt_age_secs_en(s.idle_seconds),
        });
    }

    for msg in unread_msgs.iter().take(3) {
        items.push(OmbroItem {
            id: format!("msg:{}", msg.id),
            provider: msg.from_provider.clone(),
            project: msg.project.clone(),
            state: "inbox".to_string(),
            title: format!(
                "Recado {} → {}",
                provider_label(&msg.from_provider),
                provider_label(&msg.to_provider)
            ),
            title_en: format!(
                "Message {} → {}",
                provider_label(&msg.from_provider),
                provider_label(&msg.to_provider)
            ),
            detail: msg.subject.clone(),
            detail_en: msg.subject.clone(),
            age_label: "novo".to_string(),
            age_label_en: "new".to_string(),
        });
    }

    for wo in recent_wos.iter().take(2) {
        let realized = crate::db::realized_work_order_tokens_saved(
            &wo.status,
            wo.verify_passed,
            wo.frontier_tokens_saved,
        );
        if realized > 0 {
            items.push(OmbroItem {
                id: format!("wo:{}", wo.id),
                provider: wo.assigned_engine.clone(),
                project: std::path::Path::new(&wo.repo_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("Projeto")
                    .to_string(),
                state: "ready".to_string(),
                title: format!("Entrega local · {}", wo.title),
                title_en: format!("Local delivery · {}", wo.title),
                detail: format!("Economizou ~{realized} tokens de assinatura."),
                detail_en: format!("Saved ~{realized} frontier tokens."),
                age_label: "pronto".to_string(),
                age_label_en: "ready".to_string(),
            });
        }
    }

    let mood = if radar.needs_attention_count > 0 || !radar.collisions.is_empty() {
        "attention"
    } else if radar.working_count > 0 {
        "working"
    } else {
        "calm"
    };

    let mut headline_pt = if !radar.collisions.is_empty() {
        let col = &radar.collisions[0];
        if col.providers.len() > 1 {
            format!(
                "Atenção: {} IAs mexendo juntas em {}",
                col.providers.len(),
                col.project
            )
        } else {
            let who = col
                .providers
                .first()
                .map(|p| provider_label(p))
                .unwrap_or("IA");
            format!(
                "Atenção: {} sessões de {} mexendo juntas em {}",
                col.session_count.max(2),
                who,
                col.project
            )
        }
    } else if radar.needs_attention_count > 0 {
        radar
            .agents
            .iter()
            .find(|i| i.state == "needs_attention")
            .map(|i| format!("{} aguarda você em {}", provider_label(&i.provider), i.project))
            .unwrap_or_else(|| {
                format!("{} agente(s) aguardando sua confirmação", radar.needs_attention_count)
            })
    } else if radar.working_count > 0 {
        format!(
            "{} agente(s) trabalhando em paralelo · tudo fluindo",
            radar.working_count
        )
    } else if !unread_msgs.is_empty() {
        format!(
            "{} recado(s) entre suas IAs aguardando leitura",
            unread_msgs.len()
        )
    } else {
        "Tudo calmo · suas IAs e sua GPU local prontas para a próxima tarefa".to_string()
    };

    let mut suggested_next_pt = if !radar.collisions.is_empty() {
        format!(
            "Reserve os arquivos de {} em Fluxo → Reservar para evitar sobrescrita.",
            radar.collisions[0].project
        )
    } else if radar.needs_attention_count > 0 {
        "Abra a sessão sinalizada abaixo para aprovar ou destravar o passo atual.".to_string()
    } else if !quota.advice_pt.is_empty() {
        quota.advice_pt.clone()
    } else {
        format!(
            "Assinatura mais folgada agora: {} · GPU local pronta a custo zero.",
            quota.coolest_provider
        )
    };

    let mut used_local_gpu = false;
    let mut model_used: Option<String> = None;

    if !use_local_gpu {
        if let Ok(guard) = cached_gpu_line().lock() {
            if let Some((ts, hl, nxt, mdl)) = guard.as_ref() {
                if (Utc::now() - *ts).num_seconds() < 240 && !hl.is_empty() {
                    headline_pt = hl.clone();
                    suggested_next_pt = nxt.clone();
                    used_local_gpu = true;
                    model_used = Some(mdl.clone());
                }
            }
        }
    } else {
        let context_lines: Vec<String> = items
            .iter()
            .take(5)
            .map(|i| format!("- [{}] {}: {}", i.state, i.title, i.detail))
            .collect();
        let prompt = format!(
            r#"Você é o "Ombro" do Equinox — um copiloto silencioso no canto da tela que dá um resumo humano, calmo e direto em português do Brasil (sem jargão técnico).
Estado atual:
- Precisando de atenção: {}
- Rodando agora: {}
- Prontos: {}
- Recados não lidos: {}
- Assinatura mais folgada (bloco 5h): {}
Eventos recentes:
{}

Responda ESTRITAMENTE em JSON válido:
{{"headline":"1 frase curta de até 75 caracteres resumindo o estado","next_step":"1 sugestão prática curta de até 110 caracteres"}}"#,
            radar.needs_attention_count,
            radar.working_count,
            radar.ready_count,
            unread_msgs.len(),
            quota.coolest_provider,
            if context_lines.is_empty() {
                "- Nenhuma sessão ativa no momento.".to_string()
            } else {
                context_lines.join("\n")
            }
        );
        let msgs = vec![
            json!({"role": "system", "content": "Responda apenas JSON estrito em português natural e calmo."}),
            json!({"role": "user", "content": prompt}),
        ];
        // F-H01: Background Ombro watcher MUST remain strictly loopback-only AND never evict warm Magnitude!
        let defer_gpu = engine.should_defer_background_ollama().await;
        if let Ok(resp) = if defer_gpu {
            Err(anyhow::anyhow!("deferred for warm Magnitude"))
        } else {
            engine.chat_loopback_only(&cfg.local_engine, &msgs, None, 0.2, 220).await
        } {
            if let Some(parsed) = parse_json(&resp.content) {
                if let (Some(h), Some(n)) = (
                    parsed.get("headline").and_then(|v| v.as_str()),
                    parsed.get("next_step").and_then(|v| v.as_str()),
                ) {
                    if !h.trim().is_empty() && !n.trim().is_empty() {
                        headline_pt = h.trim().to_string();
                        suggested_next_pt = n.trim().to_string();
                        used_local_gpu = true;
                        model_used = Some(resp.model.clone());
                        if let Ok(mut guard) = cached_gpu_line().lock() {
                            *guard = Some((
                                Utc::now(),
                                headline_pt.clone(),
                                suggested_next_pt.clone(),
                                resp.model,
                            ));
                        }
                    }
                }
            }
        }
    }

    let headline_en = if !radar.collisions.is_empty() {
        let col = &radar.collisions[0];
        if col.providers.len() > 1 {
            format!("Heads up: {} AIs editing {} concurrently", col.providers.len(), col.project)
        } else {
            let who = col.providers.first().map(|p| provider_label(p)).unwrap_or("AI");
            format!("Heads up: {} {} sessions editing {}", col.session_count.max(2), who, col.project)
        }
    } else if radar.needs_attention_count > 0 {
        radar
            .agents
            .iter()
            .find(|i| i.state == "needs_attention")
            .map(|i| format!("{} waiting on you in {}", provider_label(&i.provider), i.project))
            .unwrap_or_else(|| format!("{} agent(s) waiting for your confirmation", radar.needs_attention_count))
    } else if radar.working_count > 0 {
        format!("{} agent(s) working in parallel · all flowing", radar.working_count)
    } else if !unread_msgs.is_empty() {
        format!("{} unread cross-AI message(s) in Inbox", unread_msgs.len())
    } else {
        "All calm · your AIs and local GPU are ready".to_string()
    };

    let suggested_next_en = if !radar.collisions.is_empty() {
        format!("Lease files in {} under Flow to prevent overwrites.", radar.collisions[0].project)
    } else if radar.needs_attention_count > 0 {
        "Open the flagged session below to approve or unblock the next step.".to_string()
    } else {
        format!(
            "Coolest subscription right now: {} · local GPU ready at zero extra API cost.",
            quota.coolest_provider
        )
    };

    OmbroSnapshot {
        generated_at: Utc::now().to_rfc3339(),
        mood: mood.to_string(),
        headline_pt,
        headline_en,
        suggested_next_pt,
        suggested_next_en,
        needs_you_count: radar.needs_attention_count,
        running_count: radar.working_count,
        ready_count: radar.ready_count,
        unread_inbox_count: unread_msgs.len(),
        active_leases_count: leases.len(),
        coolest_provider: quota.coolest_provider,
        used_local_gpu,
        model_used,
        items,
    }
}

/// Checks if any session newly entered `needs_attention` and fires a single native OS notification.
pub fn maybe_notify_ombro_changes(db: &Db, cfg: &EquinoxConfig) {
    if !cfg.remote.ombro_notifications {
        return;
    }
    let radar = insights::compute_attention_radar(db);
    let Ok(mut seen) = notified_keys().lock() else {
        return;
    };
    let active_attention: HashSet<String> = radar
        .agents
        .iter()
        .filter(|i| i.state == "needs_attention")
        .map(|i| format!("{}:{}", i.provider, i.id))
        .collect();
    seen.retain(|k| active_attention.contains(k));
    for item in radar.agents.iter().filter(|i| i.state == "needs_attention") {
        let key = format!("{}:{}", item.provider, item.id);
        if seen.insert(key) {
            let title = format!("Equinox Ombro · {}", provider_label(&item.provider));
            let body = format!("{} precisa de você: {}", item.project, item.state_reason);
            notify::send_desktop_notification(&title, &body);
        }
    }
}

fn provider_label(p: &str) -> &'static str {
    match p.to_ascii_lowercase().as_str() {
        "claude" => "Claude",
        "codex" => "Codex",
        "gemini" | "antigravity" => "Antigravity",
        "local" => "GPU Local",
        _ => "Agente",
    }
}

fn parse_json(raw: &str) -> Option<serde_json::Value> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
        return Some(v);
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    serde_json::from_str::<serde_json::Value>(&trimmed[start..=end]).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ombro_helpers_and_json_parser_work() {
        assert_eq!(fmt_age_secs(20), "agora");
        assert_eq!(fmt_age_secs(300), "5m");
        assert_eq!(fmt_age_secs(7200), "2h");
        let parsed = parse_json("```json\n{\"headline\":\"Tudo bem\",\"next_step\":\"Seguir\"}\n```").unwrap();
        assert_eq!(parsed["headline"], "Tudo bem");
    }
}
