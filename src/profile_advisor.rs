use crate::catalog::{HfDiscoveredGem, ModelRecommendation};
use crate::config::{self, EquinoxConfig, HardwareProfile, UserProfileConfig};
use crate::db::{Db, NewMemory};
use crate::insights;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskMixSlice {
    pub category: String,
    pub label_pt: String,
    pub count: usize,
    pub share_pct: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArenaModelEvidence {
    pub model: String,
    pub best_score: f32,
    pub avg_tps: f32,
    pub blind_wins: u32,
    pub judge_score: Option<f32>,
    pub runs_count: u32,
    pub latest_suite: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedUserProfile {
    pub configured: UserProfileConfig,
    pub effective_role: String,
    pub effective_role_label_pt: String,
    pub effective_priority: String,
    pub effective_priority_label_pt: String,
    pub effective_language: String,
    pub effective_language_label_pt: String,
    pub effective_multitask: String,
    pub effective_multitask_label_pt: String,
    pub detected_stacks: Vec<String>,
    pub task_mix: Vec<TaskMixSlice>,
    pub connected_providers: Vec<String>,
    pub coolest_provider: String,
    pub active_local_model: String,
    pub arena_tested_count: usize,
    pub confidence_pct: u8,
    pub auto_inferred: bool,
    pub signals_summary_pt: String,
    #[serde(skip_serializing_if = "HashMap::is_empty", default)]
    pub arena_evidence: HashMap<String, ArenaModelEvidence>,
    #[serde(skip_serializing_if = "HashMap::is_empty", default)]
    pub real_world_roi: HashMap<String, crate::adaptive::ModelRealWorldRoi>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalDuoPick {
    pub id: String,
    pub name: String,
    pub role_label_pt: String,
    pub size_gb: f32,
    #[serde(default)]
    pub fit: String,
    pub fit_label: String,
    pub profile_match: u8,
    pub why_pt: String,
    pub already_installed: bool,
    pub active: bool,
    #[serde(default)]
    pub backend: String,
    #[serde(default)]
    pub placement: crate::config::ModelPlacement,
    #[serde(default)]
    pub verified_score: Option<u8>,
    #[serde(default)]
    pub source_ref: String,
    /// F-H02: Canonical target endpoint identity bound to this tier recommendation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_endpoint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalDuoRecommendation {
    pub daily_driver: LocalDuoPick,
    pub heavy_hitter: Option<LocalDuoPick>,
    /// P3 3-Pick upgrade: `🧠 Capacidade Máxima` (highest-capacity MoE / Magnitude tiered pick)
    #[serde(default)]
    pub max_capacity: Option<LocalDuoPick>,
    pub rationale_pt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiSquadScenario {
    pub id: String,
    pub task_pt: String,
    /// "claude" | "codex" | "gemini" | "local"
    pub best_ai: String,
    pub best_label: String,
    pub fallback_label: String,
    pub why_pt: String,
    pub cost_hint: String,
    pub is_local_free: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileAdvisorReport {
    pub profile: ResolvedUserProfile,
    pub local_duo: Option<LocalDuoRecommendation>,
    pub squad: Vec<AiSquadScenario>,
    pub headline_pt: String,
    pub next_tip_pt: String,
}

/// C15-M07: Lossless canonical competitor key (preserves punctuation like `-`, `:`, `/` so
/// `model-a:7b` and `modela:7b` NEVER collide in Arena evidence!).
fn evidence_key(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

pub fn role_label_pt(role: &str) -> &'static str {
    match role {
        "fullstack" => "Full-Stack",
        "backend" => "Backend / Systems",
        "gamedev" => "Game Dev / 3D",
        "data_ai" => "Dados / IA / ML",
        "mobile" => "Mobile",
        "product_writing" => "Produto & Escrita",
        _ => "Full-Stack",
    }
}

pub fn priority_label_pt(priority: &str) -> &'static str {
    match priority {
        "speed_multitask" => "Velocidade & Multitarefa",
        "max_quality" => "Máxima Inteligência",
        "long_context" => "Contexto Longo",
        "privacy_offline" => "Máximo Offline ($0)",
        _ => "Equilíbrio Inteligente",
    }
}

pub fn language_label_pt(lang: &str) -> &'static str {
    match lang {
        "en" => "English",
        "bilingual" => "Bilíngue (PT+EN)",
        _ => "Português BR",
    }
}

pub fn multitask_label_pt(mt: &str) -> &'static str {
    match mt {
        "heavy" => "Pesado (2–3 IAs + IDE)",
        "light" => "Leve (1 IDE / foco único)",
        _ => "Equilibrado",
    }
}

fn provider_display(p: &str) -> &'static str {
    match p {
        "claude" => "Claude",
        "codex" => "Codex",
        "gemini" => "Gemini / Antigravity",
        "local" => "GPU Local",
        _ => "Frontier",
    }
}

/// Fast (<2ms per repo) top-level manifest fingerprint — zero deep directory walks!
fn sniff_repo_stacks(repo_path: &str, stacks: &mut Vec<String>, seen: &mut HashSet<String>) {
    let root = Path::new(repo_path);
    if !root.is_dir() {
        return;
    }
    let mut add = |name: &str| {
        let key = name.to_ascii_lowercase();
        if seen.insert(key) {
            stacks.push(name.to_string());
        }
    };

    if root.join("Cargo.toml").is_file() {
        add("Rust");
    }
    if root.join("go.mod").is_file() {
        add("Go");
    }
    if root.join("pyproject.toml").is_file() || root.join("requirements.txt").is_file() {
        add("Python");
    }
    if root.join("composer.json").is_file() {
        add("PHP");
    }
    if root.join("pubspec.yaml").is_file() {
        add("Flutter");
    }
    if root.join("Package.swift").is_file() {
        add("Swift");
    }
    if root.join("supabase").is_dir() {
        add("SQL/Supabase");
    }
    if root.join("Assets").is_dir() && root.join("ProjectSettings").is_dir() {
        add("Unity/C#");
    }
    if let Ok(rd) = std::fs::read_dir(root) {
        for e in rd.flatten().take(40) {
            let n = e.file_name().to_string_lossy().to_ascii_lowercase();
            if n.ends_with(".uproject") {
                add("Unreal/C++");
            } else if n.ends_with(".csproj") || n.ends_with(".sln") {
                add("C#/.NET");
            } else if n == "pom.xml" || n == "build.gradle" || n == "build.gradle.kts" {
                add("Java/Kotlin");
            }
        }
    }

    for pkg_path in [root.join("package.json"), root.join("web").join("package.json")] {
        if let Ok(raw) = std::fs::read_to_string(&pkg_path) {
            let low = raw.to_ascii_lowercase();
            if low.contains("typescript") {
                add("TypeScript");
            } else {
                add("JavaScript");
            }
            if low.contains("\"react\"") || low.contains("\"next\"") {
                add("React/Next");
            }
            if low.contains("\"vue\"") || low.contains("\"nuxt\"") {
                add("Vue/Nuxt");
            }
            if low.contains("\"three\"") || low.contains("babylon") || low.contains("phaser") {
                add("3D/WebGL");
            }
            if low.contains("supabase") || low.contains("prisma") || low.contains("drizzle") {
                add("SQL/Supabase");
            }
        }
    }
}

/// Extracts real LOCAL Arena performance + Blind A/B votes + AI Judge scores from SQLite runs.
/// Backward-compatible wrapper scoped to the canonical default IPv4 Ollama base.
#[cfg(test)]
pub fn collect_arena_evidence(db: &Db) -> HashMap<String, ArenaModelEvidence> {
    collect_arena_evidence_for_origin(db, "http://127.0.0.1:11434")
}

/// C11-M08 + C12-M08 + C12-M09: Extracts real LOCAL Arena performance strictly scoped to
/// `target_ollama_base` (with case-sensitive path identity!), filtering out cloud targets,
/// separating different Ollama gateways (e.g. `/Team` vs `/team`), matching typed keys with
/// case-sensitive paths, and discarding invalid blind votes for nonexistent task IDs!
pub fn collect_arena_evidence_for_origin(
    db: &Db,
    target_ollama_base: &str,
) -> HashMap<String, ArenaModelEvidence> {
    let mut map: HashMap<String, ArenaModelEvidence> = HashMap::new();
    let Ok(rows) = db.list_arena_runs(25) else {
        return map;
    };
    let canonical_target_base =
        crate::config::LocalEngineConfig::canonicalize_native_ollama_base(target_ollama_base)
            .unwrap_or_else(|| target_ollama_base.trim().trim_end_matches('/').to_string());
    for payload in rows {
        let Ok(run) = crate::arena::deserialize_arena_run(&payload) else {
            continue;
        };
        // C14-M07: Exclude cancelled partial runs from authoritative model recommendations!
        if run.cancelled {
            continue;
        }
        // C15-M04: `legacy_tasks_omitted` survives re-serialization & wire transport, distinguishing
        // genuinely absent legacy `tasks` from explicit `"tasks": []`!
        let has_task_metadata = run.results.iter().any(|r| !r.legacy_tasks_omitted);
        let mut model_name_counts: HashMap<String, usize> = HashMap::new();
        for r in &run.results {
            *model_name_counts.entry(evidence_key(&r.model)).or_insert(0) += 1;
        }
        // C13-M07 + C14-M04 + C15-M04 + C16-L02: Deterministic trimmed-key resolution:
        // 1) Exact trimmed key (`raw_tid == tid`) always wins (even if `""` or `"tie"`).
        // 2) Otherwise, if multiple non-exact padded aliases exist for `tid` and disagree, DROP `tid`
        //    deterministically instead of letting HashMap iteration order pick a winner!
        let mut exact_votes: HashMap<String, String> = HashMap::new();
        let mut alias_votes: HashMap<String, HashSet<String>> = HashMap::new();
        for (raw_tid, raw_winner) in &run.blind_votes {
            let tid = raw_tid.trim();
            if tid.is_empty() {
                continue;
            }
            let winner = raw_winner.trim().to_string();
            if raw_tid == tid {
                exact_votes.insert(tid.to_string(), winner);
            } else {
                alias_votes.entry(tid.to_string()).or_default().insert(winner);
            }
        }
        let mut canonical_votes: HashMap<String, String> = exact_votes;
        for (tid, winners) in alias_votes {
            if !canonical_votes.contains_key(&tid) && winners.len() == 1 {
                if let Some(only) = winners.into_iter().next() {
                    canonical_votes.insert(tid, only);
                }
            }
        }
        let normalized_votes: HashMap<String, String> = canonical_votes
            .into_iter()
            .filter(|(_, winner)| !winner.is_empty() && !winner.eq_ignore_ascii_case("tie"))
            .collect();
        // C14-M08 + C15-M07: Deduplicate historical evidence per lossless `(run, evidence_key)`!
        let mut seen_run_competitors: HashSet<String> = HashSet::new();
        let mut seen_run_competitor_tasks: HashSet<(String, String)> = HashSet::new();
        for mr in &run.results {
            // C13-M11: Exclude all-error / infrastructure-failed targets from recommendation evidence!
            if crate::arena::is_arena_result_all_errors(mr) {
                continue;
            }
            // C11-M08: Exclude cloud benchmark competitors from local GPU model recommendations!
            let is_local = mr.provider_kind.trim().is_empty()
                || mr.provider_kind.eq_ignore_ascii_case("local");
            if !is_local {
                continue;
            }
            // C12-M08: Scope evidence strictly to `canonical_target_base` (case-sensitive path!).
            // Unknown-origin legacy records are eligible ONLY on canonical `http://127.0.0.1:11434`.
            let explicit_origin = if mr.origin_inferred_legacy {
                None
            } else {
                mr.endpoint_base.as_deref().or(run.ollama_base.as_deref())
            };
            match explicit_origin {
                Some(orig) => {
                    let canon_orig =
                        crate::config::LocalEngineConfig::canonicalize_native_ollama_base(orig)
                            .unwrap_or_else(|| orig.trim().trim_end_matches('/').to_string());
                    if canon_orig != canonical_target_base {
                        continue;
                    }
                }
                None => {
                    if canonical_target_base != "http://127.0.0.1:11434" {
                        continue;
                    }
                }
            }
            let k = evidence_key(&mr.model);
            if k.is_empty() {
                continue;
            }
            let is_unambiguous_bare = model_name_counts.get(&k).copied().unwrap_or(0) == 1;
            let judge_sc = run.judge_verdict.as_ref().and_then(|jv| {
                jv.model_scores
                    .iter()
                    .find(|(jm, _)| {
                        crate::arena::arena_typed_key_matches_result(
                            jm,
                            mr,
                            run.ollama_base.as_deref(),
                        )
                    })
                    .map(|(_, v)| *v)
                    .or_else(|| {
                        if !is_unambiguous_bare {
                            return None;
                        }
                        jv.model_scores
                            .iter()
                            .find(|(jm, _)| {
                                let t = jm.trim();
                                let tl = t.to_ascii_lowercase();
                                !tl.starts_with("local:")
                                    && !tl.starts_with("cloud:")
                                    && evidence_key(t) == k
                            })
                            .map(|(_, v)| *v)
                    })
            });
            let mr_task_ids: HashSet<String> = mr
                .tasks
                .iter()
                .map(|t| t.task_id.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            let mut bwins = 0u32;
            for (tid, winner) in &normalized_votes {
                // C13-M07 + C14-M04: Each vote MUST belong to THIS competitor's actual task set whenever `tasks` metadata exists!
                if has_task_metadata && !mr_task_ids.contains(tid) {
                    continue;
                }
                // C14-M08: Never count the same `(run, competitor, task_id)` twice even if duplicate result rows exist —
                // only claim the key when `winner` actually matches `mr` so a non-matching row can never swallow a win!
                let wl = winner.to_ascii_lowercase();
                let matches_mr = if wl.starts_with("local:") || wl.starts_with("cloud:") {
                    crate::arena::arena_typed_key_matches_result(
                        winner,
                        mr,
                        run.ollama_base.as_deref(),
                    )
                } else {
                    is_unambiguous_bare && evidence_key(winner) == k
                };
                if matches_mr && seen_run_competitor_tasks.insert((k.clone(), tid.clone())) {
                    bwins += 1;
                }
            }

            let is_dup_competitor_row = !seen_run_competitors.insert(k.clone());
            let entry = map.entry(k).or_insert_with(|| ArenaModelEvidence {
                model: mr.model.clone(),
                best_score: mr.overall_score,
                avg_tps: mr.speed_avg_tps,
                blind_wins: 0,
                judge_score: judge_sc,
                runs_count: 0,
                latest_suite: run.suite_label_pt.clone(),
            });
            if mr.overall_score > entry.best_score {
                entry.best_score = mr.overall_score;
            }
            if !is_dup_competitor_row {
                if entry.runs_count == 0 {
                    entry.avg_tps = mr.speed_avg_tps;
                    entry.latest_suite = run.suite_label_pt.clone();
                } else {
                    entry.avg_tps =
                        ((entry.avg_tps * entry.runs_count as f32) + mr.speed_avg_tps)
                            / (entry.runs_count as f32 + 1.0);
                }
                entry.runs_count += 1;
            }
            entry.blind_wins += bwins;
            if entry.judge_score.is_none() && judge_sc.is_some() {
                entry.judge_score = judge_sc;
            }
        }
    }
    for v in map.values_mut() {
        v.best_score = (v.best_score * 10.0).round() / 10.0;
        v.avg_tps = (v.avg_tps * 10.0).round() / 10.0;
    }
    map
}

fn find_arena_evidence(
    map: &HashMap<String, ArenaModelEvidence>,
    candidates: &[String],
) -> Option<ArenaModelEvidence> {
    // C15-M07 + C16-M05: Strictly exact lossless canonical identity + explicit `:latest` equivalence!
    // NO punctuation-stripping fuzzy fallback (prevents `qwen3:14b` from inheriting `qwen314b` evidence!).
    for c in candidates {
        let ek = evidence_key(c);
        if ek.is_empty() {
            continue;
        }
        if let Some(ev) = map.get(&ek) {
            return Some(ev.clone());
        }
        if !ek.contains(':') {
            if let Some(ev) = map.get(&format!("{ek}:latest")) {
                return Some(ev.clone());
            }
        } else if let Some(bare) = ek.strip_suffix(":latest") {
            if let Some(ev) = map.get(bare) {
                return Some(ev.clone());
            }
        }
    }
    None
}

/// Resolves the live hybrid user profile in <12ms combining explicit UserProfileConfig
/// with real local signals (active repos, work order mix, Shared Brain, Arena & connected AIs).
pub fn resolve_user_profile(
    db: &Db,
    cfg: &EquinoxConfig,
    hw: &HardwareProfile,
) -> ResolvedUserProfile {
    resolve_user_profile_inner(db, cfg, hw, true)
}

pub fn resolve_user_profile_inner(
    db: &Db,
    cfg: &EquinoxConfig,
    hw: &HardwareProfile,
    include_live_quota: bool,
) -> ResolvedUserProfile {
    let user_cfg = cfg.user_profile.clone();

    // 1. Collect stacks (user picks first, then auto-detected from active repos + Shared Brain)
    let mut stacks: Vec<String> = Vec::new();
    let mut seen_stacks: HashSet<String> = HashSet::new();
    for s in &user_cfg.stacks {
        let clean = s.trim();
        if !clean.is_empty() && seen_stacks.insert(clean.to_ascii_lowercase()) {
            stacks.push(clean.to_string());
        }
    }

    let mut seen_repos: HashSet<String> = HashSet::new();
    let wos = db.list_work_orders(120).unwrap_or_default();
    let mut cat_counts: HashMap<&'static str, usize> = HashMap::new();

    for wo in &wos {
        let rp = wo.repo_path.trim();
        if !rp.is_empty() && seen_repos.insert(rp.to_ascii_lowercase()) {
            sniff_repo_stacks(rp, &mut stacks, &mut seen_stacks);
        }
        let cat = wo.task_category.to_ascii_lowercase();
        let bucket = if cat.contains("test") {
            "tests"
        } else if cat.contains("doc") || cat.contains("review") || cat.contains("summary") {
            "docs_review"
        } else if cat.contains("debug") || cat.contains("fix") {
            "debug"
        } else if cat.contains("json") || cat.contains("tool") || cat.contains("i18n") {
            "structured"
        } else {
            "coding"
        };
        *cat_counts.entry(bucket).or_insert(0) += 1;
    }

    if let Ok(hfs) = db.list_session_handoffs(None, None, 20) {
        for h in hfs {
            let rp = h.repo_path.trim();
            if !rp.is_empty() && seen_repos.insert(rp.to_ascii_lowercase()) {
                sniff_repo_stacks(rp, &mut stacks, &mut seen_stacks);
            }
        }
    }

    if let Ok(mems) = db.list_memories(None, None, 40) {
        let mut blob = String::new();
        for m in mems {
            if matches!(m.kind.as_str(), "user_profile" | "preference" | "project") {
                blob.push(' ');
                blob.push_str(&m.title);
                blob.push(' ');
                blob.push_str(&m.content);
            }
        }
        let low = blob.to_ascii_lowercase();
        for (needle, label) in [
            ("typescript", "TypeScript"),
            ("rust", "Rust"),
            ("python", "Python"),
            ("supabase", "SQL/Supabase"),
            ("postgres", "SQL/Supabase"),
            ("react", "React/Next"),
            ("vue", "Vue/Nuxt"),
            ("laravel", "PHP"),
            ("flutter", "Flutter"),
            ("golang", "Go"),
            ("three.js", "3D/WebGL"),
            ("webgl", "3D/WebGL"),
            ("unreal", "Unreal/C++"),
            ("unity", "Unity/C#"),
        ] {
            if low.contains(needle) && seen_stacks.insert(label.to_ascii_lowercase()) {
                stacks.push(label.to_string());
            }
        }
    }
    stacks.truncate(8);

    // 2. Task mix breakdown
    let total_wos: usize = cat_counts.values().sum();
    let mut task_mix: Vec<TaskMixSlice> = cat_counts
        .into_iter()
        .map(|(cat, count)| {
            let label_pt = match cat {
                "tests" => "Testes unitários",
                "docs_review" => "Revisão & Docs",
                "debug" => "Debug & Correções",
                "structured" => "JSON / i18n / Agentes",
                _ => "Código & Refatoração",
            }
            .to_string();
            let share_pct = if total_wos > 0 {
                (((count as f32 / total_wos as f32) * 100.0).round() as u8).min(100)
            } else {
                0
            };
            TaskMixSlice {
                category: cat.to_string(),
                label_pt,
                count,
                share_pct,
            }
        })
        .collect();
    task_mix.sort_by(|a, b| b.count.cmp(&a.count));

    // 3. Connected paid providers + coolest quota provider right now
    let mut connected_providers = Vec::new();
    for (name, bin) in [
        ("claude", cfg.providers.claude_bin.as_str()),
        ("codex", cfg.providers.codex_bin.as_str()),
        ("gemini", cfg.providers.gemini_bin.as_str()),
    ] {
        let installed = config::which_binary(bin).is_some()
            || (name == "gemini"
                && dirs::home_dir()
                    .map(|h| h.join(".gemini").join("antigravity").is_dir())
                    .unwrap_or(false));
        if installed {
            connected_providers.push(name.to_string());
        }
    }

    let coolest_provider = if include_live_quota {
        insights::compute_quota_radar(db, cfg).coolest_provider
    } else {
        connected_providers
            .first()
            .cloned()
            .unwrap_or_else(|| "claude".to_string())
    };

    // 4. Infer effective role if set to "auto"
    let auto_inferred = user_cfg.role == "auto" && user_cfg.stacks.is_empty() && user_cfg.focus_note.trim().is_empty();
    let stack_low: Vec<String> = stacks.iter().map(|s| s.to_ascii_lowercase()).collect();
    let has_stack = |k: &str| stack_low.iter().any(|s| s.contains(k));

    let effective_role = if user_cfg.role != "auto" && !user_cfg.role.trim().is_empty() {
        user_cfg.role.trim().to_ascii_lowercase()
    } else if has_stack("unreal") || has_stack("unity") || (has_stack("3d/webgl") && !has_stack("sql")) {
        "gamedev".to_string()
    } else if (has_stack("flutter") || has_stack("swift")) && !has_stack("rust") && !has_stack("go") {
        "mobile".to_string()
    } else if has_stack("python") && !has_stack("typescript") && !has_stack("react") && !has_stack("vue") {
        "data_ai".to_string()
    } else if (has_stack("rust") || has_stack("go") || has_stack("c#")) && !has_stack("react") && !has_stack("vue") {
        "backend".to_string()
    } else if !stacks.is_empty() {
        "fullstack".to_string()
    } else {
        "fullstack".to_string()
    };

    // 5. Effective multitask load (auto detects "heavy" when user runs 2+ frontier AIs or RAM is tight)
    let effective_multitask = if user_cfg.multitask_load != "auto" && !user_cfg.multitask_load.trim().is_empty() {
        user_cfg.multitask_load.trim().to_ascii_lowercase()
    } else if connected_providers.len() >= 2 || hw.ram_available_mb < 10_000 {
        "heavy".to_string()
    } else {
        "light".to_string()
    };

    let effective_priority = if matches!(
        user_cfg.priority.as_str(),
        "balanced" | "speed_multitask" | "max_quality" | "long_context" | "privacy_offline"
    ) {
        user_cfg.priority.clone()
    } else {
        "balanced".to_string()
    };

    let effective_language = if matches!(user_cfg.language.as_str(), "pt" | "en" | "bilingual") {
        user_cfg.language.clone()
    } else {
        "pt".to_string()
    };

    // 6. Arena real evidence (strictly scoped to configured loopback Ollama origin!) + Applied Adaptive Trajectory Net ROI
    let active_ollama_base = crate::setup::resolve_configured_ollama_native_base(&cfg.local_engine);
    let arena_evidence = collect_arena_evidence_for_origin(db, &active_ollama_base);
    let arena_tested_count = arena_evidence.len();
    let real_world_roi = crate::adaptive::collect_model_real_world_roi(db);

    // 7. Profile richness confidence (45% Day-0 -> up to 98% with repos + WOs + Arena + explicit prefs)
    let mut conf: i32 = 45;
    if !stacks.is_empty() {
        conf += 15;
    }
    if total_wos >= 3 {
        conf += 12;
    }
    if arena_tested_count >= 1 {
        conf += 14;
    }
    if !auto_inferred {
        conf += 12;
    }
    let confidence_pct = conf.clamp(45, 98) as u8;

    let mut summary_parts = vec![format!(
        "{}{}",
        role_label_pt(&effective_role),
        if user_cfg.role == "auto" { " (auto)" } else { "" }
    )];
    if !stacks.is_empty() {
        summary_parts.push(stacks.iter().take(3).cloned().collect::<Vec<_>>().join(", "));
    }
    if effective_multitask == "heavy" {
        summary_parts.push(format!(
            "{} IAs em paralelo",
            connected_providers.len().max(2)
        ));
    }
    if arena_tested_count > 0 {
        summary_parts.push(format!("{arena_tested_count} medido(s) na Arena"));
    } else {
        summary_parts.push(language_label_pt(&effective_language).to_string());
    }

    ResolvedUserProfile {
        configured: user_cfg,
        effective_role_label_pt: role_label_pt(&effective_role).to_string(),
        effective_role,
        effective_priority_label_pt: priority_label_pt(&effective_priority).to_string(),
        effective_priority,
        effective_language_label_pt: language_label_pt(&effective_language).to_string(),
        effective_language,
        effective_multitask_label_pt: multitask_label_pt(&effective_multitask).to_string(),
        effective_multitask,
        detected_stacks: stacks,
        task_mix,
        connected_providers,
        coolest_provider,
        active_local_model: cfg.local_engine.model.clone(),
        arena_tested_count,
        confidence_pct,
        auto_inferred,
        signals_summary_pt: summary_parts.join(" · "),
        arena_evidence,
        real_world_roi,
    }
}

/// Computes a truly personalized Profile Match % (0..100), human micro-reasons, and contextual
/// `why_for_you_pt` for every catalog model, fusing hardware physics, user profile, stack,
/// language, Work Order telemetry, and REAL Arena runs!
pub fn apply_profile_to_models(
    models: &mut [ModelRecommendation],
    profile: &ResolvedUserProfile,
    use_case: &str,
) {
    let stack_low: Vec<String> = profile
        .detected_stacks
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let is_coder_role = matches!(
        profile.effective_role.as_str(),
        "fullstack" | "backend" | "gamedev" | "mobile"
    );
    let is_data_role = profile.effective_role == "data_ai";
    let is_writing_role = profile.effective_role == "product_writing";
    let wants_pt = profile.effective_language == "pt" || profile.effective_language == "bilingual";
    let heavy_multitask = profile.effective_multitask == "heavy"
        || profile.effective_priority == "speed_multitask";
    let heavy_tests = profile
        .task_mix
        .iter()
        .any(|t| t.category == "tests" && t.share_pct >= 25);

    for m in models.iter_mut() {
        // C12-M08: Attach local Ollama Arena evidence strictly to Ollama catalog entries (NEVER
        // bleeding Ollama benchmark scores into Magnitude or managed llama-server models!).
        let arena_ev = if m.install_method.eq_ignore_ascii_case("ollama") {
            let mut cands = vec![m.source_ref.clone(), m.id.clone(), m.name.clone()];
            if let Some(ref repo) = m.hf_repo {
                cands.push(repo.clone());
            }
            find_arena_evidence(&profile.arena_evidence, &cands)
        } else {
            None
        };
        m.arena_perf = arena_ev.clone();

        // 1. Role & Priority weighted base capability (0..100)
        let code = m.scores.code as f32;
        let agents = m.scores.agents as f32;
        let reasoning = m.scores.reasoning as f32;
        let eff = m.scores.efficiency as f32;

        let mut base = if is_writing_role {
            reasoning * 0.38 + eff * 0.32 + agents * 0.18 + code * 0.12
        } else if is_data_role {
            reasoning * 0.36 + code * 0.34 + eff * 0.18 + agents * 0.12
        } else {
            // Fullstack / Backend / GameDev / Mobile
            code * 0.34 + agents * 0.30 + eff * 0.22 + reasoning * 0.14
        };

        // 2. Priority adjustments
        let mut reasons: Vec<String> = Vec::new();
        match profile.effective_priority.as_str() {
            "speed_multitask" => {
                if m.fit == "ideal" && m.vram_headroom_gb >= 3.5 {
                    base += 8.0;
                    reasons.push(format!(
                        "Folga real de {:.1} GB VRAM",
                        m.vram_headroom_gb
                    ));
                } else if m.fit == "tight" {
                    base -= 14.0;
                }
            }
            "max_quality" => {
                base += ((code.max(reasoning) - 75.0).max(0.0)) * 0.35;
                if m.fit == "good" {
                    base += 4.5;
                }
            }
            "long_context" => {
                if m.context_k >= 128 {
                    base += 6.5;
                    reasons.push(format!("Contexto longo {}K", m.context_k));
                }
                if m.architecture.contains("Mamba") {
                    base += 6.0;
                    reasons.push("KV-cache Mamba-2 ultraleve".into());
                }
            }
            "privacy_offline" => {
                if m.fit == "ideal" || m.fit == "good" {
                    base += 5.0;
                }
                if m.license.contains("Apache") || m.license.contains("MIT") {
                    base += 3.0;
                    reasons.push(format!("Licença aberta {}", m.license));
                }
            }
            _ => {}
        }

        // 3. Heavy multitasking (2-3 frontier AIs + IDE open simultaneously)
        if heavy_multitask {
            if m.fit == "ideal" && m.vram_headroom_gb >= 3.0 {
                base += 6.0;
                if reasons.len() < 3 {
                    reasons.push(format!(
                        "0 spill c/ {} IAs abertas",
                        profile.connected_providers.len().max(2)
                    ));
                }
            } else if m.fit == "tight" {
                base -= 12.0;
            }
        }

        // 4. Language (PT-BR fluency) bonus for families empirically strong in Portuguese
        let fam_low = m.family.to_ascii_lowercase();
        let id_low = m.id.to_ascii_lowercase();
        if wants_pt
            && (fam_low.contains("qwen")
                || fam_low.contains("gemma")
                || fam_low.contains("glm")
                || fam_low.contains("cogito")
                || fam_low.contains("gpt")
                || fam_low.contains("mistral"))
        {
            base += if is_writing_role { 5.5 } else { 2.0 };
            if is_writing_role && reasons.len() < 3 {
                reasons.push("Português natural".into());
            }
        }

        // 5. Stack & real task-mix affinity
        if is_coder_role && !stack_low.is_empty() {
            let coder_specialist = id_low.contains("coder")
                || id_low.contains("devstral")
                || id_low.contains("qwen3.5")
                || id_low.contains("qwen3")
                || id_low.contains("cogito")
                || id_low.contains("rnj");
            if coder_specialist {
                base += 4.0;
                let top_stack = profile
                    .detected_stacks
                    .iter()
                    .take(2)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" + ");
                if !top_stack.is_empty() && reasons.len() < 3 {
                    reasons.push(format!("Forte em {top_stack}"));
                }
            }
            if heavy_tests && (id_low.contains("coder") || id_low.contains("qwen3.5") || id_low.contains("devstral")) {
                base += 3.0;
                if reasons.len() < 3 {
                    reasons.push("Alto acerto em testes".into());
                }
            }
        }

        // 6. REAL Evidence Fusion: User's own Arena Runs + Blind A/B Wins + AI Judge + Work Orders!
        if let Some(ref ev) = arena_ev {
            // Pull score decisively toward real empirical result measured on THIS GPU!
            base = base * 0.62 + ev.best_score * 0.38;
            if ev.blind_wins > 0 {
                base += (ev.blind_wins as f32 * 3.0).min(9.0);
            }
            if let Some(js) = ev.judge_score {
                base = base * 0.85 + js * 0.15;
            }
            reasons.insert(
                0,
                format!(
                    "Arena real: {:.0}/100 · {:.0} tok/s",
                    ev.best_score, ev.avg_tps
                ),
            );
        }
        if let Some(ref lp) = m.local_perf {
            if lp.tasks_run >= 3 {
                let delta = ((lp.avg_quality - 70.0) * 0.22).clamp(-8.0, 7.0);
                base += delta;
                if arena_ev.is_none() && lp.avg_quality >= 78.0 {
                    reasons.insert(
                        0,
                        format!(
                            "Na sua GPU: {:.0}/100 ({} tarefas)",
                            lp.avg_quality, lp.tasks_run
                        ),
                    );
                }
            }
        }
        // Applied Trajectory Real-World Net ROI evidence from Adaptive Economics
        let rw_roi = profile
            .real_world_roi
            .get(&m.source_ref.to_ascii_lowercase())
            .or_else(|| profile.real_world_roi.get(&m.id.to_ascii_lowercase()));
        if let Some(rw) = rw_roi {
            if rw.total_runs >= 2 {
                if rw.avg_net_roi_usd > 0.0 && rw.first_pass_pct >= 75 {
                    base += (rw.highest_profitable_level as f32 * 1.6 + 2.0).min(7.5);
                    if reasons.len() < 3 {
                        reasons.push(format!(
                            "ROI real: +US${:.2}/task (L{} · {}% 1ª pass.)",
                            rw.avg_net_roi_usd, rw.highest_profitable_level, rw.first_pass_pct
                        ));
                    }
                } else if rw.avg_net_roi_usd < 0.0 {
                    base -= 5.0;
                    if reasons.len() < 3 {
                        reasons.push(format!("Retrabalho alto ({}%)", rw.rework_pct));
                    }
                }
            }
        }

        // 7. Hardware physics cap — never recommend an OOM/spill model above a clean GPU fit!
        let final_match = if m.fit == "too_heavy" {
            (base * 0.45).round().clamp(14.0, 49.0) as u8
        } else if m.fit == "tight" {
            (base * 0.76).round().clamp(28.0, 78.0) as u8
        } else if m.fit == "good" {
            base.round().clamp(42.0, 96.0) as u8
        } else {
            base.round().clamp(45.0, 99.0) as u8
        };

        m.profile_match = final_match;
        reasons.truncate(3);
        m.profile_reasons_pt = reasons;

        // 8. Rewrite human `why_for_you_pt` tailored directly to THIS user's profile & evidence!
        let stack_str = if profile.detected_stacks.is_empty() {
            profile.effective_role_label_pt.clone()
        } else {
            profile
                .detected_stacks
                .iter()
                .take(2)
                .cloned()
                .collect::<Vec<_>>()
                .join("/")
        };

        m.why_for_you_pt = if let Some(ref ev) = arena_ev {
            format!(
                "Comprovado na sua máquina: {:.1}/100 na Arena a {:.0} tok/s{} — {}.",
                ev.best_score,
                ev.avg_tps,
                if ev.blind_wins > 0 {
                    format!(" (+{} voto(s) no Modo Cego)", ev.blind_wins)
                } else {
                    String::new()
                },
                if m.fit == "ideal" {
                    format!("100% VRAM com {:.1} GB livres", m.vram_headroom_gb)
                } else {
                    m.fit_label.clone()
                }
            )
        } else if m.fit == "ideal" {
            format!(
                "Encaixe {}% para seu perfil {} ({stack_str}): roda 100% em VRAM com {:.1} GB livres{}.",
                final_match,
                profile.effective_role_label_pt,
                m.vram_headroom_gb,
                if heavy_multitask {
                    " sem travar suas IAs paralelas"
                } else {
                    ""
                }
            )
        } else if m.fit == "good" {
            format!(
                "Teto de qualidade para {} ({stack_str}): usa quase toda sua GPU — ideal quando não há processos pesados na VRAM.",
                profile.effective_role_label_pt
            )
        } else if m.fit == "tight" {
            format!(
                "Transborda ~{:.1} GB para RAM — para seu perfil {}, modelos 100% GPU entregam mais agilidade no dia a dia.",
                m.ram_spill_gb, profile.effective_multitask_label_pt
            )
        } else {
            format!(
                "Exige {:.1} GB de VRAM — acima da sua GPU atual; melhor manter para máquinas de 24–48 GB.",
                m.total_vram_needed_gb
            )
        };
    }

    // When user is on default "for_you" view, sort directly by Profile Match!
    if use_case == "for_you" {
        models.sort_by(|a, b| {
            let a_fits = a.fit != "too_heavy";
            let b_fits = b.fit != "too_heavy";
            b_fits
                .cmp(&a_fits)
                .then_with(|| b.profile_match.cmp(&a.profile_match))
                .then_with(|| b.scores.overall.cmp(&a.scores.overall))
        });
        for m in models.iter_mut() {
            m.recommended = false;
        }
        if let Some(best) = models
            .iter_mut()
            .find(|m| m.fit == "ideal" || m.fit == "good")
        {
            best.recommended = true;
        }
    }
}

/// Also aligns Hugging Face Radar discoveries to the user's real profile & stack!
pub fn apply_profile_to_hf_gems(gems: &mut [HfDiscoveredGem], profile: &ResolvedUserProfile) {
    let is_coder = matches!(
        profile.effective_role.as_str(),
        "fullstack" | "backend" | "gamedev" | "mobile"
    );
    let is_data = profile.effective_role == "data_ai";
    let wants_long_ctx = profile.effective_priority == "long_context";

    for g in gems.iter_mut() {
        let id_l = g.repo_id.to_ascii_lowercase();
        let mut bonus: i32 = 0;
        if is_coder && (id_l.contains("cod") || id_l.contains("swe") || id_l.contains("devstral") || id_l.contains("fable")) {
            bonus += 8;
        }
        if is_data && (id_l.contains("reason") || id_l.contains("math") || id_l.contains("think") || id_l.contains("r1")) {
            bonus += 8;
        }
        if wants_long_ctx && g.context_k >= 128 {
            bonus += 6;
        }
        if profile.effective_multitask == "heavy" && g.fit == "ideal" {
            bonus += 5;
        }
        g.gem_score = (g.gem_score as i32 + bonus).clamp(15, 99) as u8;
    }

    gems.sort_by(|a, b| {
        let a_fits = a.fit != "too_heavy";
        let b_fits = b.fit != "too_heavy";
        b_fits
            .cmp(&a_fits)
            .then_with(|| b.gem_score.cmp(&a.gem_score))
            .then_with(|| b.likes.cmp(&a.likes))
    });
}

/// P3 3-Pick Local Recommendation:
/// 1) `⚡ Rápido` — Fast 100% VRAM 0-spill daily driver for compression, Ombro & L0/L1
/// 2) `⚖️ Equilibrado` — High-intelligence VRAM coding/agents specialist for daily Work Orders
/// 3) `🧠 Capacidade Máxima` — Highest-capacity MoE / Magnitude tiered specialist (VRAM -> RAM -> NVMe)
pub fn build_local_duo(
    models: &[ModelRecommendation],
    profile: &ResolvedUserProfile,
) -> Option<LocalDuoRecommendation> {
    let verified_of = |m: &ModelRecommendation| -> Option<u8> {
        m.arena_perf
            .as_ref()
            .map(|a| a.best_score.round().clamp(0.0, 100.0) as u8)
            .or_else(|| {
                m.local_perf
                    .as_ref()
                    .filter(|p| p.tasks_run >= 2)
                    .map(|p| p.avg_quality.round().clamp(0.0, 100.0) as u8)
            })
    };

    let daily = models
        .iter()
        .filter(|m| m.fit == "ideal" && m.size_gb <= 10.5 && m.install_method != "magnitude")
        .max_by_key(|m| (m.profile_match as i32) * 10 + (m.scores.efficiency as i32))
        .or_else(|| {
            models
                .iter()
                .find(|m| m.install_method != "magnitude" && (m.fit == "ideal" || m.fit == "good"))
        })
        .or_else(|| models.iter().find(|m| m.fit == "ideal" || m.fit == "good"))?;

    let heavy = models
        .iter()
        .filter(|m| {
            m.id != daily.id
                && m.install_method != "magnitude"
                && (m.fit == "ideal" || m.fit == "good")
                && (m.scores.code.max(m.scores.agents).max(m.scores.reasoning)
                    >= daily.scores.code.max(daily.scores.agents)
                    || m.size_gb > daily.size_gb)
        })
        .max_by_key(|m| {
            let cap = if profile.effective_role == "data_ai" || profile.effective_role == "product_writing" {
                m.scores.reasoning as i32
            } else {
                (m.scores.agents as i32 + m.scores.code as i32) / 2
            };
            cap * 10 + m.profile_match as i32
        });

    let heavy_id = heavy.map(|h| h.id.as_str());
    let max_cap = models
        .iter()
        .filter(|m| {
            m.id != daily.id
                && Some(m.id.as_str()) != heavy_id
                && m.fit != "too_heavy"
                && (m.install_method == "magnitude"
                    || m.placement != crate::config::ModelPlacement::VramOnly
                    || m.scores.code.max(m.scores.reasoning) >= 88)
        })
        .max_by_key(|m| {
            let mag_boost = if m.install_method == "magnitude" { 120 } else { 0 };
            let cap = (m.scores.code as i32 + m.scores.agents as i32 + m.scores.reasoning as i32) / 3;
            mag_boost + cap * 10 + m.profile_match as i32
        });

    // L-04: Condition the `100% VRAM` promise strictly on `ModelPlacement::VramOnly`!
    let daily_is_pure_vram = daily.placement == crate::config::ModelPlacement::VramOnly;
    let daily_pick = LocalDuoPick {
        id: daily.id.clone(),
        name: daily.name.clone(),
        role_label_pt: if daily_is_pure_vram {
            "⚡ Rápido · 100% VRAM".into()
        } else {
            format!("⚡ Rápido · {}", daily.placement.label_pt())
        },
        size_gb: daily.size_gb,
        fit: daily.fit.clone(),
        fit_label: daily.fit_label.clone(),
        profile_match: daily.profile_match,
        why_pt: if daily_is_pure_vram {
            format!(
                "{} — mantém a GPU folgada ({:.1} GB livres) para testes, resumos e trabalho em paralelo.",
                daily.speed_hint, daily.vram_headroom_gb
            )
        } else {
            format!(
                "{} — melhor equilíbrio diário para a memória atual ({}).",
                daily.speed_hint,
                daily.placement.label_pt()
            )
        },
        already_installed: daily.already_installed,
        active: daily.active,
        backend: daily.recommended_backend.clone(),
        placement: daily.placement,
        verified_score: verified_of(daily),
        source_ref: daily.source_ref.clone(),
        target_endpoint: daily.target_endpoint.clone(),
    };

    let heavy_pick = heavy.map(|h| LocalDuoPick {
        id: h.id.clone(),
        name: h.name.clone(),
        role_label_pt: if profile.effective_role == "data_ai" || profile.effective_role == "product_writing" {
            "⚖️ Equilibrado · Raciocínio".into()
        } else {
            "⚖️ Equilibrado · Código/Agentes".into()
        },
        size_gb: h.size_gb,
        fit: h.fit.clone(),
        fit_label: h.fit_label.clone(),
        profile_match: h.profile_match,
        why_pt: h.tagline.clone(),
        already_installed: h.already_installed,
        active: h.active,
        backend: h.recommended_backend.clone(),
        placement: h.placement,
        verified_score: verified_of(h),
        source_ref: h.source_ref.clone(),
        target_endpoint: h.target_endpoint.clone(),
    });

    let max_capacity_pick = max_cap.map(|mc| LocalDuoPick {
        id: mc.id.clone(),
        name: mc.name.clone(),
        role_label_pt: if mc.install_method == "magnitude" {
            "🧠 Capacidade Máxima · Magnitude".into()
        } else {
            "🧠 Capacidade Máxima".into()
        },
        size_gb: mc.size_gb,
        fit: mc.fit.clone(),
        fit_label: mc.fit_label.clone(),
        profile_match: mc.profile_match,
        why_pt: mc.tagline.clone(),
        already_installed: mc.already_installed,
        active: mc.active,
        backend: mc.recommended_backend.clone(),
        placement: mc.placement,
        verified_score: verified_of(mc),
        source_ref: mc.source_ref.clone(),
        target_endpoint: mc.target_endpoint.clone(),
    });

    let fast_placement_note = if daily_is_pure_vram {
        "0 spill"
    } else {
        daily_pick.placement.label_pt()
    };
    let rationale_pt = match (&heavy_pick, &max_capacity_pick) {
        (Some(hp), Some(mc)) => format!(
            "3 faixas p/ {}: {} na faixa rápida ({fast_placement_note}), {} no equilíbrio e {} via {} para máxima capacidade local.",
            profile.effective_role_label_pt,
            daily_pick.name,
            hp.name,
            mc.name,
            if mc.backend == "magnitude" { "Magnitude (VRAM+RAM/NVMe)" } else { "GPU local" }
        ),
        (Some(hp), None) => format!(
            "Para seu perfil {} ({}), deixe {} ativo no piloto automático e acione {} quando quiser máxima precisão local.",
            profile.effective_role_label_pt,
            profile.effective_multitask_label_pt,
            daily_pick.name,
            hp.name
        ),
        _ => format!(
            "Na sua GPU atual, {} já entrega o melhor equilíbrio para seu perfil {}.",
            daily_pick.name, profile.effective_role_label_pt
        ),
    };

    Some(LocalDuoRecommendation {
        daily_driver: daily_pick,
        heavy_hitter: heavy_pick,
        max_capacity: max_capacity_pick,
        rationale_pt,
    })
}

/// Builds the personalized "Qual IA usar para quê" multi-AI routing squad (Claude / Codex / Gemini + Local GPU).
pub fn build_ai_squad(
    profile: &ResolvedUserProfile,
    best_local: Option<&ModelRecommendation>,
) -> Vec<AiSquadScenario> {
    let has = |p: &str| profile.connected_providers.iter().any(|x| x == p);
    let has_claude = has("claude");
    let has_codex = has("codex");
    let has_gemini = has("gemini");

    let local_name = best_local
        .map(|m| m.source_ref.clone())
        .or_else(|| {
            if !profile.active_local_model.trim().is_empty() {
                Some(profile.active_local_model.clone())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "qwen3.5:9b".to_string());

    let local_arena_note = best_local
        .and_then(|m| m.arena_perf.as_ref())
        .map(|ev| format!(" ({:.0}/100 · {:.0} tok/s na sua Arena)", ev.best_score, ev.avg_tps))
        .unwrap_or_default();

    let stack_label = if profile.detected_stacks.is_empty() {
        profile.effective_role_label_pt.clone()
    } else {
        profile
            .detected_stacks
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ")
    };

    let coolest = profile.coolest_provider.as_str();
    let quota_hint = |p: &str| -> String {
        if coolest.eq_ignore_ascii_case(p) {
            "Assinatura · quota mais folgada agora".into()
        } else {
            "Assinatura ativa".into()
        }
    };

    let pick_frontier = |prefs: &[&str]| -> (String, String) {
        let mut found: Vec<&str> = prefs.iter().copied().filter(|p| has(p)).collect();
        if found.is_empty() {
            for p in &profile.connected_providers {
                found.push(p.as_str());
            }
        }
        let primary = found.first().copied().unwrap_or("local").to_string();
        let fallback = found
            .get(1)
            .copied()
            .map(provider_display)
            .unwrap_or("GPU Local")
            .to_string();
        (primary, fallback)
    };

    if profile.effective_role == "product_writing" {
        let (arch_ai, arch_fb) = pick_frontier(&["claude", "gemini", "codex"]);
        let (res_ai, res_fb) = pick_frontier(&["gemini", "claude", "codex"]);
        let (rev_ai, _rev_fb) = pick_frontier(&["codex", "claude", "gemini"]);
        return vec![
            AiSquadScenario {
                id: "strategy".into(),
                task_pt: "PRDs, estratégia e textos longos".into(),
                best_label: provider_display(&arch_ai).into(),
                fallback_label: arch_fb,
                why_pt: format!(
                    "Melhor nuance e estrutura argumentativa em {} para decisões de produto.",
                    profile.effective_language_label_pt
                ),
                cost_hint: if arch_ai == "local" { "$0 Local".into() } else { quota_hint(&arch_ai) },
                is_local_free: arch_ai == "local",
                best_ai: arch_ai,
            },
            AiSquadScenario {
                id: "local_drafts".into(),
                task_pt: "Resumos, e-mails, revisão rápida e notas".into(),
                best_ai: "local".into(),
                best_label: format!("GPU Local ({local_name})"),
                fallback_label: if has_gemini { "Gemini".into() } else { "Claude".into() },
                why_pt: format!(
                    "Roda offline a custo zero{local_arena_note} sem gastar limite das suas assinaturas."
                ),
                cost_hint: "$0 Local · instantâneo".into(),
                is_local_free: true,
            },
            AiSquadScenario {
                id: "research".into(),
                task_pt: "Pesquisa profunda e documentos gigantes".into(),
                best_label: provider_display(&res_ai).into(),
                fallback_label: res_fb,
                why_pt: "Janela de contexto massiva para cruzar dezenas de páginas, PDFs e planilhas.".into(),
                cost_hint: if res_ai == "local" { "$0 Local".into() } else { quota_hint(&res_ai) },
                is_local_free: res_ai == "local",
                best_ai: res_ai,
            },
            AiSquadScenario {
                id: "structured".into(),
                task_pt: "Extrair JSON, checklists e tabelas limpas".into(),
                best_ai: "local".into(),
                best_label: format!("GPU Local ({local_name})"),
                fallback_label: provider_display(&rev_ai).into(),
                why_pt: "Tarefas determinísticas e repetitivas rendem maior economia no modelo local.".into(),
                cost_hint: "$0 Local · alta fidelidade".into(),
                is_local_free: true,
            },
        ];
    }

    if profile.effective_role == "data_ai" {
        let (model_ai, model_fb) = pick_frontier(&["claude", "gemini", "codex"]);
        let (code_ai, code_fb) = pick_frontier(&["codex", "claude", "gemini"]);
        let (ctx_ai, ctx_fb) = pick_frontier(&["gemini", "claude", "codex"]);
        return vec![
            AiSquadScenario {
                id: "architecture".into(),
                task_pt: "Modelagem de dados, SQL complexo e arquitetura".into(),
                best_label: provider_display(&model_ai).into(),
                fallback_label: model_fb,
                why_pt: format!("Mais preciso para desenhar schemas, métricas e trade-offs em {stack_label}."),
                cost_hint: if model_ai == "local" { "$0 Local".into() } else { quota_hint(&model_ai) },
                is_local_free: model_ai == "local",
                best_ai: model_ai,
            },
            AiSquadScenario {
                id: "notebooks".into(),
                task_pt: "Pipelines Python, scripts ETL e refatoração".into(),
                best_label: provider_display(&code_ai).into(),
                fallback_label: code_fb,
                why_pt: "Execução cirúrgica de múltiplos módulos com verificação automática.".into(),
                cost_hint: if code_ai == "local" { "$0 Local".into() } else { quota_hint(&code_ai) },
                is_local_free: code_ai == "local",
                best_ai: code_ai.clone(),
            },
            AiSquadScenario {
                id: "local_etl".into(),
                task_pt: "Testes unitários, compressão de logs e mocks".into(),
                best_ai: "local".into(),
                best_label: format!("GPU Local ({local_name})"),
                fallback_label: provider_display(&code_ai).into(),
                why_pt: format!("Enxuga logs gigantes e cria testes a $0{local_arena_note} antes de enviar pro frontier."),
                cost_hint: "$0 Local · poupa 60–90% tokens".into(),
                is_local_free: true,
            },
            AiSquadScenario {
                id: "papers".into(),
                task_pt: "Leitura de papers, datasets grandes e síntese".into(),
                best_label: provider_display(&ctx_ai).into(),
                fallback_label: ctx_fb,
                why_pt: "Ideal para contexto longo sem estourar a janela de trabalho.".into(),
                cost_hint: if ctx_ai == "local" { "$0 Local".into() } else { quota_hint(&ctx_ai) },
                is_local_free: ctx_ai == "local",
                best_ai: ctx_ai,
            },
        ];
    }

    // Software Engineering roles: fullstack / backend / gamedev / mobile
    let (arch_ai, arch_fb) = if coolest == "gemini" && has_gemini && !has_claude {
        pick_frontier(&["gemini", "codex"])
    } else {
        pick_frontier(&["claude", "gemini", "codex"])
    };

    // For heavy multi-file coding, prefer whichever of Codex/Claude has cooler quota right now!
    let heavy_prefs: [&str; 3] = if coolest == "codex" && has_codex {
        ["codex", "claude", "gemini"]
    } else if coolest == "claude" && has_claude {
        ["claude", "codex", "gemini"]
    } else if coolest == "gemini" && has_gemini {
        ["gemini", "codex", "claude"]
    } else {
        ["codex", "claude", "gemini"]
    };
    let (heavy_ai, heavy_fb) = pick_frontier(&heavy_prefs);

    // Second-opinion reviewer: intentionally pick a DIFFERENT provider from heavy_ai when available!
    let rev_prefs: Vec<&str> = ["codex", "claude", "gemini"]
        .into_iter()
        .filter(|p| *p != heavy_ai.as_str())
        .collect();
    let (rev_ai, rev_fb) = if rev_prefs.is_empty() {
        ("local".to_string(), "GPU Local".to_string())
    } else {
        pick_frontier(&rev_prefs)
    };

    let (long_ai, long_fb) = pick_frontier(&["gemini", "claude", "codex"]);

    vec![
        AiSquadScenario {
            id: "architecture".into(),
            task_pt: "Arquitetura, planos e debug difícil".into(),
            best_label: provider_display(&arch_ai).into(),
            fallback_label: arch_fb,
            why_pt: format!(
                "Mais forte para estruturar decisões difíceis e invariantes em {stack_label}."
            ),
            cost_hint: if arch_ai == "local" { "$0 Local".into() } else { quota_hint(&arch_ai) },
            is_local_free: arch_ai == "local",
            best_ai: arch_ai,
        },
        AiSquadScenario {
            id: "heavy_code".into(),
            task_pt: "Features grandes e edições multi-arquivo (>450 linhas)".into(),
            best_label: provider_display(&heavy_ai).into(),
            fallback_label: heavy_fb,
            why_pt: format!(
                "Priorizado agora pela folga de quota em tempo real — evita travar a GPU local em arquivos grandes."
            ),
            cost_hint: if heavy_ai == "local" { "$0 Local".into() } else { quota_hint(&heavy_ai) },
            is_local_free: heavy_ai == "local",
            best_ai: heavy_ai,
        },
        AiSquadScenario {
            id: "local_offload".into(),
            task_pt: "Testes unitários, i18n, mocks e comprimir logs".into(),
            best_ai: "local".into(),
            best_label: format!("GPU Local ({local_name})"),
            fallback_label: if has_codex { "Codex".into() } else { "Claude".into() },
            why_pt: format!(
                "Fatias atômicas de 1–2 arquivos rodam em 10–30s a custo zero{local_arena_note}."
            ),
            cost_hint: "$0 Local · maior ROI".into(),
            is_local_free: true,
        },
        AiSquadScenario {
            id: "second_opinion".into(),
            task_pt: "Segundo par de olhos e revisão de diff".into(),
            best_label: provider_display(&rev_ai).into(),
            fallback_label: if rev_ai == "local" { rev_fb } else { format!("GPU Local ({local_name})") },
            why_pt: "Usar uma IA diferente de quem escreveu o código pega regressões que o mesmo modelo deixa passar.".into(),
            cost_hint: if rev_ai == "local" { "$0 Local".into() } else { quota_hint(&rev_ai) },
            is_local_free: rev_ai == "local",
            best_ai: rev_ai,
        },
        AiSquadScenario {
            id: "long_ctx".into(),
            task_pt: "Explorar repos gigantes, docs e pesquisa web".into(),
            best_label: provider_display(&long_ai).into(),
            fallback_label: long_fb,
            why_pt: "Janela longa + leitura ampla de codebase preservam o limite curto dos outros providers.".into(),
            cost_hint: if long_ai == "local" { "$0 Local".into() } else { quota_hint(&long_ai) },
            is_local_free: long_ai == "local",
            best_ai: long_ai,
        },
    ]
}

/// Generates a personalized executive headline + next actionable tip for the Profile Advisor & Catalog.
pub fn build_advisor_copy(
    profile: &ResolvedUserProfile,
    models: &[ModelRecommendation],
    usable_vram_gb: f32,
) -> (String, String, String) {
    let top = models
        .iter()
        .find(|m| m.recommended)
        .or_else(|| models.iter().find(|m| m.fit == "ideal" || m.fit == "good"));

    let stack_str = if profile.detected_stacks.is_empty() {
        profile.effective_role_label_pt.clone()
    } else {
        profile
            .detected_stacks
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ")
    };

    let headline = match top {
        Some(best) => format!(
            "Para seu perfil {} ({stack_str}): {} lidera com {}% de match",
            profile.effective_role_label_pt, best.name, best.profile_match
        ),
        None => format!(
            "Perfil {} ({stack_str}) · {:.1} GB VRAM úteis",
            profile.effective_role_label_pt, usable_vram_gb
        ),
    };

    let detail = match top {
        Some(best) => format!(
            "{} · Prioridade: {} ({}).",
            best.why_for_you_pt,
            profile.effective_priority_label_pt,
            profile.effective_multitask_label_pt
        ),
        None => "Ajuste seu perfil para refinar as recomendações de IA e modelos locais.".into(),
    };

    let installed_count = models.iter().filter(|m| m.already_installed).count();
    let next_tip = if profile.arena_tested_count == 0 {
        "Rode 1 duelo na Arena com seu stack real para calibrar o ranking com números reais da sua GPU.".into()
    } else if installed_count <= 1 {
        "Instale 1 modelo rival (0 spill) para comparar lado a lado no Modo Cego da Arena.".into()
    } else if profile.auto_inferred {
        "Perfil auto-detectado com base nos seus repos — clique em \"Editar perfil\" se quiser priorizar contexto longo ou máxima qualidade.".into()
    } else {
        format!(
            "Tudo calibrado ({}% de confiança): mantenha {} nas micro-fatias ($0) e {} mais folgado agora para tarefas pesadas.",
            profile.confidence_pct,
            top.map(|m| m.source_ref.as_str()).unwrap_or("GPU Local"),
            provider_display(&profile.coolest_provider)
        )
    };

    (headline, detail, next_tip)
}

/// Persists a crisp `user_profile` summary into Shared Brain so Claude, Codex, and Gemini
/// automatically inherit the user's explicit role/stack/priority on Turn 1!
pub fn sync_profile_to_shared_brain(db: &Db, profile: &ResolvedUserProfile) {
    let title = "Perfil Vivo do Usuário (Equinox)".to_string();
    let stacks = if profile.detected_stacks.is_empty() {
        "auto".to_string()
    } else {
        profile.detected_stacks.join(", ")
    };
    let focus = if profile.configured.focus_note.trim().is_empty() {
        String::new()
    } else {
        format!("\n- Foco declarado: {}", profile.configured.focus_note.trim())
    };
    let content = format!(
        "- Papel: {}\n- Stack principal: {}\n- Prioridade: {}\n- Carga multitarefa: {}\n- Idioma preferido: {}\n- Provedores conectados: {}{}",
        profile.effective_role_label_pt,
        stacks,
        profile.effective_priority_label_pt,
        profile.effective_multitask_label_pt,
        profile.effective_language_label_pt,
        if profile.connected_providers.is_empty() {
            "Local".to_string()
        } else {
            profile.connected_providers.join(", ")
        },
        focus
    );

    if let Ok(existing) = db.list_memories(Some("global"), Some("user_profile"), 20) {
        for m in existing {
            if m.title == title {
                let _ = db.delete_memory(&m.id);
            }
        }
    }

    let _ = db.insert_memory(NewMemory {
        kind: "user_profile".into(),
        scope: "global".into(),
        title,
        content,
        source_provider: "equinox".into(),
        tags: vec!["profile".into(), "advisor".into()],
        pinned: true,
    });
}

/// Builds a complete `ProfileAdvisorReport` from an already-scored catalog + profile.
pub fn build_profile_advisor_report(
    profile: ResolvedUserProfile,
    models: &[ModelRecommendation],
    usable_vram_gb: f32,
) -> ProfileAdvisorReport {
    let best_local = models
        .iter()
        .find(|m| m.recommended)
        .or_else(|| models.iter().find(|m| m.fit == "ideal" || m.fit == "good"));
    let local_duo = build_local_duo(models, &profile);
    let squad = build_ai_squad(&profile, best_local);
    let (headline_pt, _detail, next_tip_pt) = build_advisor_copy(&profile, models, usable_vram_gb);
    ProfileAdvisorReport {
        profile,
        local_duo,
        squad,
        headline_pt,
        next_tip_pt,
    }
}

/// Ultra-fast 1-line recommendation string for the `Agora` dashboard hero banner.
pub fn build_agora_profile_hint(db: &Db, cfg: &EquinoxConfig, coolest_provider: &str) -> String {
    let hw = config::detect_hardware();
    let prof = resolve_user_profile_inner(db, cfg, &hw, false);
    let local_label = if !cfg.local_engine.model.trim().is_empty() {
        cfg.local_engine.model.trim().to_string()
    } else {
        "GPU local".to_string()
    };
    let arena_tag = find_arena_evidence(&prof.arena_evidence, &[local_label.clone()])
        .map(|ev| format!(" ({:.0}/100 na Arena)", ev.best_score))
        .unwrap_or_default();
    format!(
        "Perfil {}: {} mais folgado · {}{} pronto ($0)",
        prof.effective_role_label_pt, coolest_provider, local_label, arena_tag
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::{ArenaModelResult, ArenaRunResult};
    use crate::catalog::recommend_for_hardware;
    use crate::config::GpuInfo;
    use std::collections::HashMap;
    use uuid::Uuid;

    fn sample_desktop_hw() -> HardwareProfile {
        HardwareProfile {
            os: "windows".into(),
            arch: "x86_64".into(),
            cpu_brand: "Ryzen 7".into(),
            cpu_cores: 16,
            ram_total_mb: 32768,
            ram_available_mb: 20000,
            equinox_rss_mb: 20.0,
            gpu: Some(GpuInfo {
                name: "RTX 4080 SUPER".into(),
                vram_total_mb: 16376,
                vram_used_mb: 1600,
                vram_free_mb: 14776,
                utilization_pct: 5,
            }),
            recommended_quant: String::new(),
            recommended_note: String::new(),
        }
    }

    #[test]
    fn profile_advisor_fuses_arena_evidence_and_builds_duo_and_squad() {
        let dir = std::env::temp_dir().join(format!("equinox_prof_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("test.db")).unwrap();

        // Persist a real Arena run where qwen3.5:9b scored 96.0 + 2 blind wins!
        let mut blind_votes = HashMap::new();
        blind_votes.insert("t1".into(), "qwen3.5:9b".into());
        blind_votes.insert("t2".into(), "qwen3.5:9b".into());
        let run = ArenaRunResult {
            id: "arn_test1".into(),
            suite: "personal".into(),
            suite_label_pt: "Meu Stack Real".into(),
            suite_label_en: "My Real Stack".into(),
            models_tested: vec!["qwen3.5:9b".into()],
            tasks_count: 2,
            winner_model: Some("qwen3.5:9b".into()),
            summary_pt: "qwen3.5:9b venceu.".into(),
            summary_en: "qwen3.5:9b won.".into(),
            duration_secs: 12.0,
            cancelled: false,
            results: vec![ArenaModelResult {
                model: "qwen3.5:9b".into(),
                rank: 1,
                overall_score: 96.0,
                quality_avg: 95.0,
                speed_avg_tps: 80.0,
                avg_latency_secs: 0.7,
                checks_passed: 8,
                checks_total: 8,
                pass_rate_pct: 100.0,
                tasks: vec![
                    crate::arena::ArenaTaskOutcome {
                        task_id: "t1".into(),
                        task_title: "T1".into(),
                        category: "coding".into(),
                        weight: 1,
                        quality_score: 96,
                        speed_score: 90,
                        total_score: 96,
                        passed_checks: 4,
                        total_checks: 4,
                        checks: vec![],
                        duration_ms: 500,
                        tokens_per_sec: 80.0,
                        output_tokens: 40,
                        output_preview: "ok".into(),
                        error: None,
                        correctness_score: 96,
                        compliance_score: 95,
                        resilience_score: 95,
                        efficiency_score: 90,
                        strict_passed: true,
                        verified_by: "static_rubric".into(),
                    },
                    crate::arena::ArenaTaskOutcome {
                        task_id: "t2".into(),
                        task_title: "T2".into(),
                        category: "coding".into(),
                        weight: 1,
                        quality_score: 95,
                        speed_score: 90,
                        total_score: 95,
                        passed_checks: 4,
                        total_checks: 4,
                        checks: vec![],
                        duration_ms: 500,
                        tokens_per_sec: 80.0,
                        output_tokens: 40,
                        output_preview: "ok".into(),
                        error: None,
                        correctness_score: 96,
                        compliance_score: 95,
                        resilience_score: 95,
                        efficiency_score: 90,
                        strict_passed: true,
                        verified_by: "static_rubric".into(),
                    },
                ],
                system_context: None,
                tested_at: None,
                reused_from_run_id: None,
                correctness_avg: 96.0,
                compliance_avg: 95.0,
                resilience_avg: 95.0,
                efficiency_avg: 90.0,
                strict_pass_count: 2,
                strict_pass_rate_pct: 100.0,
                provider_kind: "local".into(),
                resolved_model: None,
                total_input_tokens: 0,
                total_output_tokens: 80,
                est_cost_usd: 0.0,
                endpoint_base: None,
                origin_inferred_legacy: false,
                legacy_tasks_omitted: false,
            }],
            blind_votes,
            judge_verdict: None,
            tasks_fingerprint: String::new(),
            ollama_base: None,
            system_context: None,
            fresh_models_count: 1,
            reused_models_count: 0,
            rubric_version: "v2_unified_50_25_15_10".into(),
            mutation_revision: 0,
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        db.insert_arena_run(
            &run.id,
            &run.suite,
            run.winner_model.as_deref(),
            &run.summary_pt,
            &serde_json::to_string(&run).unwrap(),
            &run.created_at,
        )
        .unwrap();

        let mut cfg = EquinoxConfig::default();
        cfg.user_profile = UserProfileConfig {
            role: "fullstack".into(),
            priority: "speed_multitask".into(),
            language: "pt".into(),
            multitask_load: "heavy".into(),
            stacks: vec!["TypeScript".into(), "Rust".into()],
            focus_note: "SaaS + micro-fatias rápidas".into(),
        };
        cfg.local_engine.model = "qwen3.5:9b".into();

        let hw = sample_desktop_hw();
        let profile = resolve_user_profile_inner(&db, &cfg, &hw, false);
        assert_eq!(profile.effective_role, "fullstack");
        assert_eq!(profile.effective_multitask, "heavy");
        assert!(profile.detected_stacks.contains(&"TypeScript".to_string()));
        assert_eq!(profile.arena_tested_count, 1);

        let mut cat = recommend_for_hardware(&hw, "for_you", &["qwen3.5:9b".into()], "qwen3.5:9b", false);
        apply_profile_to_models(&mut cat.models, &profile, "for_you");

        let qwen = cat.models.iter().find(|m| m.id == "qwen3.5:9b").unwrap();
        assert!(qwen.profile_match >= 90, "expected >=90 match with 96 Arena score, got {}", qwen.profile_match);
        assert!(qwen.arena_perf.is_some());
        assert!(qwen.why_for_you_pt.contains("Arena"));

        let report = build_profile_advisor_report(profile, &cat.models, cat.usable_vram_gb);
        let duo = report.local_duo.as_ref().expect("local_duo must exist");
        assert!(duo.heavy_hitter.is_some(), "P3: balanced pick must exist");
        let max_cap = duo.max_capacity.as_ref().expect("P3: 3-pick max_capacity must exist on 16GB/64GB desktop");
        assert_eq!(max_cap.backend, "magnitude", "P3: max_capacity should recommend Magnitude MoE tiering!");
        assert_ne!(max_cap.placement, crate::config::ModelPlacement::VramOnly);
        assert_eq!(report.squad.len(), 5);
        assert!(report.squad.iter().any(|s| s.is_local_free));

        // Product/Writing role should adapt squad scenarios cleanly
        cfg.user_profile.role = "product_writing".into();
        let w_prof = resolve_user_profile_inner(&db, &cfg, &hw, false);
        let w_squad = build_ai_squad(&w_prof, Some(qwen));
        assert!(w_squad.iter().any(|s| s.id == "strategy"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn c11_m08_profile_advisor_isolates_local_vs_cloud_same_name_arena_evidence() {
        let dir = std::env::temp_dir().join(format!("equinox_c12_pa_m08_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("test.db")).unwrap();

        let local_key = "local:http://127.0.0.1:11434/v1:codex/gpt-5:high";
        let cloud_key = "cloud:codex:codex/gpt-5:high";
        let mut blind_votes = HashMap::new();
        blind_votes.insert("t1".into(), local_key.into());
        blind_votes.insert("t2".into(), cloud_key.into());
        let mut j_scores = HashMap::new();
        j_scores.insert(local_key.into(), 82.0f32);
        j_scores.insert(cloud_key.into(), 99.0f32);

        let mk_task = |tid: &str| crate::arena::ArenaTaskOutcome {
            task_id: tid.into(),
            task_title: tid.into(),
            category: "coding".into(),
            weight: 1,
            quality_score: 80,
            speed_score: 80,
            total_score: 80,
            passed_checks: 1,
            total_checks: 1,
            checks: vec![],
            duration_ms: 500,
            tokens_per_sec: 45.0,
            output_tokens: 25,
            output_preview: "ok".into(),
            error: None,
            correctness_score: 80,
            compliance_score: 80,
            resilience_score: 80,
            efficiency_score: 80,
            strict_passed: true,
            verified_by: "static_rubric".into(),
        };
        let mk = |pk: &str, score: f32, ep: Option<String>| ArenaModelResult {
            model: "codex/gpt-5:high".into(),
            rank: 1,
            overall_score: score,
            quality_avg: score,
            speed_avg_tps: 45.0,
            avg_latency_secs: 1.0,
            checks_passed: 2,
            checks_total: 2,
            pass_rate_pct: 100.0,
            tasks: vec![mk_task("t1"), mk_task("t2")],
            system_context: None,
            tested_at: None,
            reused_from_run_id: None,
            correctness_avg: score,
            compliance_avg: score,
            resilience_avg: score,
            efficiency_avg: score,
            strict_pass_count: 2,
            strict_pass_rate_pct: 100.0,
            provider_kind: pk.into(),
            resolved_model: None,
            total_input_tokens: 0,
            total_output_tokens: 50,
            est_cost_usd: 0.0,
            endpoint_base: ep,
            origin_inferred_legacy: false,
            legacy_tasks_omitted: false,
        };
        let run = ArenaRunResult {
            id: "arn_pa_m08".into(),
            suite: "codigo_tools".into(),
            suite_label_pt: "Código & Tools".into(),
            suite_label_en: "Code & Tools".into(),
            models_tested: vec!["codex/gpt-5:high".into(), "codex/gpt-5:high".into()],
            tasks_count: 2,
            winner_model: Some("codex/gpt-5:high".into()),
            summary_pt: "ok".into(),
            summary_en: "ok".into(),
            duration_secs: 2.0,
            cancelled: false,
            results: vec![
                mk("local", 80.0, Some("http://127.0.0.1:11434".into())),
                mk("codex", 99.0, None),
            ],
            blind_votes,
            judge_verdict: Some(crate::arena::ArenaJudgeVerdict {
                judge_provider: "local".into(),
                judged_at: chrono::Utc::now().to_rfc3339(),
                summary_pt: "ok".into(),
                model_scores: j_scores,
                model_notes: HashMap::new(),
            }),
            tasks_fingerprint: "fp".into(),
            ollama_base: Some("http://127.0.0.1:11434".into()),
            system_context: None,
            fresh_models_count: 2,
            reused_models_count: 0,
            rubric_version: "v2".into(),
            mutation_revision: 0,
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        db.insert_arena_run(
            &run.id,
            &run.suite,
            run.winner_model.as_deref(),
            &run.summary_pt,
            &serde_json::to_string(&run).unwrap(),
            &run.created_at,
        )
        .unwrap();

        let evidence = collect_arena_evidence(&db);
        let ev = evidence
            .get(&evidence_key("codex/gpt-5:high"))
            .expect("local evidence should be collected");
        assert_eq!(ev.runs_count, 1, "C11-M08: Cloud target MUST NOT inflate local runs_count!");
        assert!((ev.best_score - 80.0).abs() < 0.1, "C11-M08: Cloud score (99) MUST NOT bleed into local best_score (80)! got {}", ev.best_score);
        assert_eq!(ev.blind_wins, 1, "C11-M08: Cloud blind win MUST NOT be credited to local competitor!");
        assert_eq!(ev.judge_score, Some(82.0), "C11-M08: Cloud judge score (99) MUST NOT override local judge score (82)!");

        // C12-M08 + C12-M09: Separate case-sensitive Ollama origins (`/Team` vs `/team`) AND filter
        // out blind votes pointing at nonexistent task IDs!
        let team_upper_key = "local:http://127.0.0.1:18080/Team/v1:qwen3.5:9b";
        let team_lower_key = "local:http://127.0.0.1:18080/team/v1:qwen3.5:9b";
        let real_task = crate::arena::ArenaTaskOutcome {
            task_id: "real_t1".into(),
            task_title: "Real".into(),
            category: "coding".into(),
            weight: 1,
            quality_score: 90,
            speed_score: 90,
            total_score: 90,
            passed_checks: 1,
            total_checks: 1,
            checks: vec![],
            duration_ms: 500,
            tokens_per_sec: 50.0,
            output_tokens: 40,
            output_preview: "ok".into(),
            error: None,
            correctness_score: 90,
            compliance_score: 90,
            resilience_score: 90,
            efficiency_score: 90,
            strict_passed: true,
            verified_by: "static_rubric".into(),
        };
        let mut mr_upper = mk("local", 93.0, Some("http://127.0.0.1:18080/Team".into()));
        mr_upper.model = "qwen3.5:9b".into();
        mr_upper.tasks = vec![real_task.clone()];
        let mut votes_upper = HashMap::new();
        votes_upper.insert("real_t1".into(), team_upper_key.into());
        votes_upper.insert("nonexistent-task".into(), team_upper_key.into());
        votes_upper.insert("real_t1_wrong_case".into(), team_lower_key.into());
        let mut scores_upper = HashMap::new();
        scores_upper.insert(team_lower_key.into(), 44.0f32);
        scores_upper.insert(team_upper_key.into(), 91.0f32);
        let run_upper = ArenaRunResult {
            id: "arn_pa_upper".into(),
            suite: "codigo_tools".into(),
            suite_label_pt: "Código & Tools".into(),
            suite_label_en: "Code & Tools".into(),
            models_tested: vec!["qwen3.5:9b".into()],
            tasks_count: 1,
            winner_model: Some("qwen3.5:9b".into()),
            summary_pt: "ok".into(),
            summary_en: "ok".into(),
            duration_secs: 1.0,
            cancelled: false,
            results: vec![mr_upper],
            blind_votes: votes_upper,
            judge_verdict: Some(crate::arena::ArenaJudgeVerdict {
                judge_provider: "local".into(),
                judged_at: chrono::Utc::now().to_rfc3339(),
                summary_pt: "ok".into(),
                model_scores: scores_upper,
                model_notes: HashMap::new(),
            }),
            tasks_fingerprint: "fp_u".into(),
            ollama_base: Some("http://127.0.0.1:18080/Team".into()),
            system_context: None,
            fresh_models_count: 1,
            reused_models_count: 0,
            rubric_version: "v2".into(),
            mutation_revision: 0,
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        db.insert_arena_run(
            &run_upper.id,
            &run_upper.suite,
            run_upper.winner_model.as_deref(),
            &run_upper.summary_pt,
            &serde_json::to_string(&run_upper).unwrap(),
            &run_upper.created_at,
        )
        .unwrap();

        let ev_upper = collect_arena_evidence_for_origin(&db, "http://127.0.0.1:18080/Team");
        let q_up = ev_upper.get(&evidence_key("qwen3.5:9b")).expect("Team evidence exists");
        assert_eq!(q_up.blind_wins, 1, "C12-M09: Nonexistent task votes MUST be filtered out!");
        assert_eq!(q_up.judge_score, Some(91.0), "C12-M08: Case-sensitive `/Team` judge score MUST NOT match `/team`!");

        let ev_lower = collect_arena_evidence_for_origin(&db, "http://127.0.0.1:18080/team");
        assert!(
            ev_lower.get(&evidence_key("qwen3.5:9b")).is_none(),
            "C12-M08: Evidence from `/Team` MUST NOT bleed into `/team`!"
        );

        // C13-M07 + C13-M11: Whitespace-alias duplicate votes count ONCE, competitor lacking task `t_only_a`
        // gets 0 blind wins for it, and all-error infrastructure failures are excluded from evidence!
        let mut mr_a = mk("local", 80.0, Some("http://127.0.0.1:18080/Iso".into()));
        mr_a.model = "iso-a:7b".into();
        let mut t_a = real_task.clone();
        t_a.task_id = "t_only_a".into();
        mr_a.tasks = vec![t_a];
        let mut mr_b = mk("local", 82.0, Some("http://127.0.0.1:18080/Iso".into()));
        mr_b.model = "iso-b:7b".into();
        let mut t_b = real_task.clone();
        t_b.task_id = "t_only_b".into();
        mr_b.tasks = vec![t_b];
        let mut mr_err = mk("local", 0.0, Some("http://127.0.0.1:18080/Iso".into()));
        mr_err.model = "iso-err:7b".into();
        let mut t_err = real_task.clone();
        t_err.task_id = "t_only_a".into();
        t_err.error = Some("GPU state persistence error".into());
        t_err.verified_by = "error".into();
        mr_err.tasks = vec![t_err];

        let mut dup_votes = HashMap::new();
        dup_votes.insert("t_only_a".into(), "local:http://127.0.0.1:18080/Iso/v1:iso-a:7b".into());
        dup_votes.insert(" t_only_a ".into(), "local:http://127.0.0.1:18080/Iso/v1:iso-b:7b".into());
        dup_votes.insert("t_only_a_alias".into(), "local:http://127.0.0.1:18080/Iso/v1:iso-b:7b".into());
        let run_iso = ArenaRunResult {
            id: "arn_c14_iso".into(),
            suite: "codigo_tools".into(),
            suite_label_pt: "Código".into(),
            suite_label_en: "Code".into(),
            models_tested: vec!["iso-a:7b".into(), "iso-b:7b".into(), "iso-err:7b".into()],
            tasks_count: 1,
            winner_model: Some("iso-b:7b".into()),
            summary_pt: "ok".into(),
            summary_en: "ok".into(),
            duration_secs: 1.0,
            cancelled: false,
            results: vec![mr_a, mr_b, mr_err],
            blind_votes: dup_votes,
            judge_verdict: None,
            tasks_fingerprint: "fp_iso".into(),
            ollama_base: Some("http://127.0.0.1:18080/Iso".into()),
            system_context: None,
            fresh_models_count: 3,
            reused_models_count: 0,
            rubric_version: "v2".into(),
            mutation_revision: 0,
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        db.insert_arena_run(
            &run_iso.id,
            &run_iso.suite,
            run_iso.winner_model.as_deref(),
            &run_iso.summary_pt,
            &serde_json::to_string(&run_iso).unwrap(),
            &run_iso.created_at,
        )
        .unwrap();
        let ev_iso = collect_arena_evidence_for_origin(&db, "http://127.0.0.1:18080/Iso");
        assert_eq!(ev_iso.get(&evidence_key("iso-a:7b")).unwrap().blind_wins, 1);
        assert_eq!(ev_iso.get(&evidence_key("iso-b:7b")).unwrap().blind_wins, 0, "C13-M07: Competitor lacking task t_only_a MUST NOT receive credit!");
        assert!(ev_iso.get(&evidence_key("iso-err:7b")).is_none(), "C13-M11: All-error target MUST be excluded from recommendation evidence!");

        // C14-M04: Exact `"t"` = `"tie"` MUST beat whitespace alias `" t "` = `"tie-a:7b"`!
        let mut mr_tie_a = mk("local", 80.0, Some("http://127.0.0.1:18080/Tie".into()));
        mr_tie_a.model = "tie-a:7b".into();
        let mut t_tie = real_task.clone();
        t_tie.task_id = "t_only_a".into();
        mr_tie_a.tasks = vec![t_tie.clone()];
        let mut mr_tie_a_dup = mr_tie_a.clone();
        mr_tie_a_dup.overall_score = 78.0;
        let mut tie_votes_2 = HashMap::new();
        tie_votes_2.insert(" t_only_a ".into(), "local:http://127.0.0.1:18080/Tie/v1:tie-a:7b".into());
        tie_votes_2.insert("t_only_a".into(), "tie".into());
        tie_votes_2.insert("t_win".into(), "local:http://127.0.0.1:18080/Tie/v1:tie-a:7b".into());
        let mut t_win = real_task.clone();
        t_win.task_id = "t_win".into();
        mr_tie_a.tasks.push(t_win.clone());
        mr_tie_a_dup.tasks.push(t_win);
        let run_tie = ArenaRunResult {
            id: "arn_c15_tie".into(),
            suite: "codigo_tools".into(),
            suite_label_pt: "Código".into(),
            suite_label_en: "Code".into(),
            models_tested: vec!["tie-a:7b".into()],
            tasks_count: 2,
            winner_model: Some("tie-a:7b".into()),
            summary_pt: "ok".into(),
            summary_en: "ok".into(),
            duration_secs: 1.0,
            cancelled: false,
            results: vec![mr_tie_a, mr_tie_a_dup],
            blind_votes: tie_votes_2,
            judge_verdict: None,
            tasks_fingerprint: "fp_tie".into(),
            ollama_base: Some("http://127.0.0.1:18080/Tie".into()),
            system_context: None,
            fresh_models_count: 1,
            reused_models_count: 0,
            rubric_version: "v2".into(),
            mutation_revision: 0,
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        db.insert_arena_run(
            &run_tie.id,
            &run_tie.suite,
            run_tie.winner_model.as_deref(),
            &run_tie.summary_pt,
            &serde_json::to_string(&run_tie).unwrap(),
            &run_tie.created_at,
        )
        .unwrap();
        let ev_tie = collect_arena_evidence_for_origin(&db, "http://127.0.0.1:18080/Tie");
        let tie_entry = ev_tie.get(&evidence_key("tie-a:7b")).unwrap();
        assert_eq!(tie_entry.blind_wins, 1, "C14-M04 + C14-M08: Exact tie suppresses alias AND duplicate row MUST count t_win only ONCE!");
        assert_eq!(tie_entry.runs_count, 1, "C14-M08: Duplicate competitor rows in same run MUST increment runs_count only ONCE!");

        // C14-M07: Cancelled run MUST be excluded from recommendation evidence!
        let mut run_cancel = run_tie.clone();
        run_cancel.id = "arn_c15_cancel".into();
        run_cancel.cancelled = true;
        run_cancel.ollama_base = Some("http://127.0.0.1:18080/Cancel".into());
        run_cancel.results.truncate(1);
        run_cancel.results[0].endpoint_base = Some("http://127.0.0.1:18080/Cancel".into());
        db.insert_arena_run(
            &run_cancel.id,
            &run_cancel.suite,
            None,
            "cancelled",
            &serde_json::to_string(&run_cancel).unwrap(),
            &run_cancel.created_at,
        )
        .unwrap();
        assert!(collect_arena_evidence_for_origin(&db, "http://127.0.0.1:18080/Cancel").is_empty());

        // C14-M04: Explicitly empty `"tasks": []` rejects blind votes (matching TS `Array.isArray(r.tasks)`),
        // while legacy JSON omitting `"tasks"` entirely preserves legacy blind votes!
        let empty_tasks_json = serde_json::json!({
            "id": "arn_c15_empty_tasks",
            "suite": "codigo_tools",
            "suite_label_pt": "Código",
            "suite_label_en": "Code",
            "models_tested": ["empty-a:7b"],
            "tasks_count": 1,
            "winner_model": "empty-a:7b",
            "summary_pt": "ok",
            "summary_en": "ok",
            "duration_secs": 1.0,
            "cancelled": false,
            "results": [{
                "model": "empty-a:7b",
                "rank": 1,
                "overall_score": 80.0,
                "quality_avg": 80.0,
                "speed_avg_tps": 50.0,
                "avg_latency_secs": 1.0,
                "checks_passed": 1,
                "checks_total": 1,
                "pass_rate_pct": 100.0,
                "tasks": [],
                "provider_kind": "local",
                "endpoint_base": "http://127.0.0.1:18080/EmptyTasks"
            }],
            "blind_votes": { "t1": "empty-a:7b" },
            "ollama_base": "http://127.0.0.1:18080/EmptyTasks",
            "created_at": chrono::Utc::now().to_rfc3339()
        });
        db.insert_arena_run(
            "arn_c15_empty_tasks",
            "codigo_tools",
            Some("empty-a:7b"),
            "ok",
            &serde_json::to_string(&empty_tasks_json).unwrap(),
            &chrono::Utc::now().to_rfc3339(),
        )
        .unwrap();
        let ev_empty = collect_arena_evidence_for_origin(&db, "http://127.0.0.1:18080/EmptyTasks");
        assert_eq!(ev_empty.get(&evidence_key("empty-a:7b")).unwrap().blind_wins, 0);

        let absent_tasks_json = serde_json::json!({
            "id": "arn_c15_absent_tasks",
            "suite": "codigo_tools",
            "suite_label_pt": "Código",
            "suite_label_en": "Code",
            "models_tested": ["legacy-a:7b"],
            "tasks_count": 1,
            "winner_model": "legacy-a:7b",
            "summary_pt": "ok",
            "summary_en": "ok",
            "duration_secs": 1.0,
            "cancelled": false,
            "results": [{
                "model": "legacy-a:7b",
                "rank": 1,
                "overall_score": 80.0,
                "quality_avg": 80.0,
                "speed_avg_tps": 50.0,
                "avg_latency_secs": 1.0,
                "checks_passed": 1,
                "checks_total": 1,
                "pass_rate_pct": 100.0,
                "provider_kind": "local",
                "endpoint_base": "http://127.0.0.1:18080/AbsentTasks"
            }],
            "blind_votes": { "t1": "legacy-a:7b" },
            "ollama_base": "http://127.0.0.1:18080/AbsentTasks",
            "created_at": chrono::Utc::now().to_rfc3339()
        });
        db.insert_arena_run(
            "arn_c15_absent_tasks",
            "codigo_tools",
            Some("legacy-a:7b"),
            "ok",
            &serde_json::to_string(&absent_tasks_json).unwrap(),
            &chrono::Utc::now().to_rfc3339(),
        )
        .unwrap();
        let ev_absent = collect_arena_evidence_for_origin(&db, "http://127.0.0.1:18080/AbsentTasks");
        assert_eq!(ev_absent.get(&evidence_key("legacy-a:7b")).unwrap().blind_wins, 1);

        // C15-M04: `deserialize_arena_run` preserves `legacy_tasks_omitted: true` across re-serialization!
        let roundtrip = crate::arena::deserialize_arena_run(&serde_json::to_string(&absent_tasks_json).unwrap()).unwrap();
        assert!(roundtrip.results[0].legacy_tasks_omitted);
        let reserialized = serde_json::to_string(&roundtrip).unwrap();
        let roundtrip2 = crate::arena::deserialize_arena_run(&reserialized).unwrap();
        assert!(roundtrip2.results[0].legacy_tasks_omitted);
        db.insert_arena_run(
            "arn_c16_absent_rt",
            "codigo_tools",
            Some("legacy-a:7b"),
            "ok",
            &reserialized,
            &chrono::Utc::now().to_rfc3339(),
        )
        .unwrap();
        let ev_rt = collect_arena_evidence_for_origin(&db, "http://127.0.0.1:18080/AbsentTasks");
        assert_eq!(ev_rt.get(&evidence_key("legacy-a:7b")).unwrap().blind_wins, 2);

        // C15-M04: Exact empty winner `""` MUST suppress whitespace-padded alias `" t "` = `"validWinner"`!
        let empty_exact_json = serde_json::json!({
            "id": "arn_c16_empty_exact",
            "suite": "codigo_tools",
            "suite_label_pt": "Código",
            "suite_label_en": "Code",
            "models_tested": ["empty-w:7b"],
            "tasks_count": 1,
            "winner_model": "empty-w:7b",
            "summary_pt": "ok",
            "summary_en": "ok",
            "duration_secs": 1.0,
            "cancelled": false,
            "results": [{
                "model": "empty-w:7b",
                "rank": 1,
                "overall_score": 80.0,
                "quality_avg": 80.0,
                "speed_avg_tps": 50.0,
                "avg_latency_secs": 1.0,
                "checks_passed": 1,
                "checks_total": 1,
                "pass_rate_pct": 100.0,
                "provider_kind": "local",
                "endpoint_base": "http://127.0.0.1:18080/EmptyExact"
            }],
            "blind_votes": { "t": "", " t ": "empty-w:7b" },
            "ollama_base": "http://127.0.0.1:18080/EmptyExact",
            "created_at": chrono::Utc::now().to_rfc3339()
        });
        db.insert_arena_run(
            "arn_c16_empty_exact",
            "codigo_tools",
            Some("empty-w:7b"),
            "ok",
            &serde_json::to_string(&empty_exact_json).unwrap(),
            &chrono::Utc::now().to_rfc3339(),
        )
        .unwrap();
        let ev_ee = collect_arena_evidence_for_origin(&db, "http://127.0.0.1:18080/EmptyExact");
        assert_eq!(ev_ee.get(&evidence_key("empty-w:7b")).unwrap().blind_wins, 0);

        // C15-M07: `model-a:7b` and `modela:7b` MUST remain distinct in lossless evidence keys!
        let mut mr_ma = mk("local", 91.0, Some("http://127.0.0.1:18080/Lossless".into()));
        mr_ma.model = "model-a:7b".into();
        let mut mr_mb = mk("local", 72.0, Some("http://127.0.0.1:18080/Lossless".into()));
        mr_mb.model = "modela:7b".into();
        let run_ll = ArenaRunResult {
            id: "arn_c16_lossless".into(),
            suite: "codigo_tools".into(),
            suite_label_pt: "Código".into(),
            suite_label_en: "Code".into(),
            models_tested: vec!["model-a:7b".into(), "modela:7b".into()],
            tasks_count: 2,
            winner_model: Some("model-a:7b".into()),
            summary_pt: "ok".into(),
            summary_en: "ok".into(),
            duration_secs: 1.0,
            cancelled: false,
            results: vec![mr_ma, mr_mb],
            blind_votes: HashMap::new(),
            judge_verdict: None,
            tasks_fingerprint: "fp_ll".into(),
            ollama_base: Some("http://127.0.0.1:18080/Lossless".into()),
            system_context: None,
            fresh_models_count: 2,
            reused_models_count: 0,
            rubric_version: "v2".into(),
            mutation_revision: 0,
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        db.insert_arena_run(
            &run_ll.id,
            &run_ll.suite,
            run_ll.winner_model.as_deref(),
            &run_ll.summary_pt,
            &serde_json::to_string(&run_ll).unwrap(),
            &run_ll.created_at,
        )
        .unwrap();
        let ev_ll = collect_arena_evidence_for_origin(&db, "http://127.0.0.1:18080/Lossless");
        assert_eq!(ev_ll.get(&evidence_key("model-a:7b")).unwrap().best_score, 91.0);
        assert_eq!(ev_ll.get(&evidence_key("modela:7b")).unwrap().best_score, 72.0);
        assert_eq!(ev_ll.get(&evidence_key("model-a:7b")).unwrap().runs_count, 1);
        assert_eq!(ev_ll.get(&evidence_key("modela:7b")).unwrap().runs_count, 1);

        // C16-M05: `qwen3:14b` MUST NOT inherit evidence from distinct model `qwen314b`!
        let mut fuzzy_map = HashMap::new();
        fuzzy_map.insert(
            evidence_key("qwen314b"),
            ArenaModelEvidence {
                model: "qwen314b".into(),
                best_score: 99.0,
                avg_tps: 80.0,
                blind_wins: 3,
                judge_score: Some(95.0),
                runs_count: 2,
                latest_suite: "Code".into(),
            },
        );
        assert!(
            find_arena_evidence(&fuzzy_map, &["qwen3:14b".into()]).is_none(),
            "C16-M05: Punctuation-stripped fuzzy match MUST NOT transfer `qwen314b` evidence to `qwen3:14b`!"
        );
        assert!(find_arena_evidence(&fuzzy_map, &["qwen314b:latest".into()]).is_some());

        // C16-L02: Conflicting padded aliases `{" t": winner, "t ": "tie"}` MUST be dropped deterministically!
        let conflict_alias_json = serde_json::json!({
            "id": "arn_c17_conflict_alias",
            "suite": "codigo_tools",
            "suite_label_pt": "Código",
            "suite_label_en": "Code",
            "models_tested": ["ca:7b"],
            "tasks_count": 1,
            "winner_model": "ca:7b",
            "summary_pt": "ok",
            "summary_en": "ok",
            "duration_secs": 1.0,
            "cancelled": false,
            "results": [{
                "model": "ca:7b",
                "rank": 1,
                "overall_score": 80.0,
                "quality_avg": 80.0,
                "speed_avg_tps": 50.0,
                "avg_latency_secs": 1.0,
                "checks_passed": 1,
                "checks_total": 1,
                "pass_rate_pct": 100.0,
                "provider_kind": "local",
                "endpoint_base": "http://127.0.0.1:18080/ConflictAlias"
            }],
            "blind_votes": { " t": "ca:7b", "t ": "tie" },
            "ollama_base": "http://127.0.0.1:18080/ConflictAlias",
            "created_at": chrono::Utc::now().to_rfc3339()
        });
        db.insert_arena_run(
            "arn_c17_conflict_alias",
            "codigo_tools",
            Some("ca:7b"),
            "ok",
            &serde_json::to_string(&conflict_alias_json).unwrap(),
            &chrono::Utc::now().to_rfc3339(),
        )
        .unwrap();
        let ev_ca = collect_arena_evidence_for_origin(&db, "http://127.0.0.1:18080/ConflictAlias");
        assert_eq!(ev_ca.get(&evidence_key("ca:7b")).unwrap().blind_wins, 0);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
