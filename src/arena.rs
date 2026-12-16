use crate::config::EquinoxConfig;
use crate::db::{ArenaTaskRow, Db};
use crate::insights;
use crate::setup;
use anyhow::{Result, anyhow};
use chrono::{Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use uuid::Uuid;

static ARENA_RUNNING: AtomicBool = AtomicBool::new(false);
static ARENA_CANCEL: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ArenaProgressState {
    pub running: bool,
    pub run_id: Option<String>,
    pub suite: String,
    pub current_model: Option<String>,
    pub current_task_title: Option<String>,
    pub completed_steps: usize,
    pub total_steps: usize,
    pub percent: u8,
    pub status_pt: String,
    pub last_tps: Option<f32>,
}

fn live_progress() -> &'static Mutex<ArenaProgressState> {
    static P: OnceLock<Mutex<ArenaProgressState>> = OnceLock::new();
    P.get_or_init(|| Mutex::new(ArenaProgressState::default()))
}

pub fn get_progress() -> ArenaProgressState {
    live_progress()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

pub fn request_cancel() -> bool {
    if ARENA_RUNNING.load(Ordering::SeqCst) {
        ARENA_CANCEL.store(true, Ordering::SeqCst);
        true
    } else {
        false
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArenaCheckResult {
    pub label: String,
    pub passed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArenaTaskOutcome {
    pub task_id: String,
    pub task_title: String,
    pub category: String,
    pub weight: u8,
    pub quality_score: u8,
    pub speed_score: u8,
    pub total_score: u8,
    pub passed_checks: usize,
    pub total_checks: usize,
    pub checks: Vec<ArenaCheckResult>,
    pub duration_ms: u64,
    pub tokens_per_sec: f32,
    pub output_tokens: u64,
    pub output_preview: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArenaModelResult {
    pub model: String,
    pub rank: usize,
    pub overall_score: f32,
    pub quality_avg: f32,
    pub speed_avg_tps: f32,
    pub avg_latency_secs: f32,
    pub checks_passed: usize,
    pub checks_total: usize,
    pub pass_rate_pct: f32,
    pub tasks: Vec<ArenaTaskOutcome>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArenaRunResult {
    pub id: String,
    pub suite: String,
    pub suite_label_pt: String,
    pub models_tested: Vec<String>,
    pub tasks_count: usize,
    pub winner_model: Option<String>,
    pub summary_pt: String,
    pub duration_secs: f32,
    pub cancelled: bool,
    pub results: Vec<ArenaModelResult>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArenaSuiteInfo {
    pub id: String,
    pub label_pt: String,
    pub description_pt: String,
    pub task_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArenaOverview {
    pub installed_models: Vec<String>,
    pub active_model: String,
    pub suites: Vec<ArenaSuiteInfo>,
    pub tasks: Vec<ArenaTaskRow>,
    pub progress: ArenaProgressState,
    pub runs: Vec<ArenaRunResult>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpsertArenaTaskReq {
    pub id: Option<String>,
    pub suite: Option<String>,
    pub title: String,
    pub category: String,
    pub prompt: String,
    #[serde(default)]
    pub must_contain: Vec<String>,
    #[serde(default)]
    pub must_not_contain: Vec<String>,
    #[serde(default)]
    pub require_json: bool,
    pub max_words: Option<u32>,
    pub weight: Option<u8>,
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StartArenaRunReq {
    pub suite: Option<String>,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub task_ids: Vec<String>,
}

/// Seeds crisp, objective built-in benchmark tasks into SQLite on first visit (never overwrites user edits).
pub fn ensure_builtin_tasks(db: &Db) -> Result<()> {
    let existing = db.list_arena_tasks()?;
    let existing_ids: HashSet<String> = existing.into_iter().map(|t| t.id).collect();
    let now = Utc::now().to_rfc3339();

    let builtins: Vec<ArenaTaskRow> = vec![
        // Suite 1: codigo_tools (5 realistic daily dev tasks)
        ArenaTaskRow {
            id: "bi_json_tool".into(),
            suite: "codigo_tools".into(),
            title: "JSON Tool-Call Estrito".into(),
            category: "tool_calling".into(),
            prompt: "Responda APENAS com um objeto JSON válido (sem markdown, sem crases, sem texto antes ou depois) contendo exatamente as chaves: \"action\" (valor \"patch_file\"), \"path\" (valor \"src/rates.ts\"), \"verify_cmd\" (valor \"npx vitest run\") e \"risk\" (valor \"low\").".into(),
            must_contain: vec!["patch_file".into(), "src/rates.ts".into(), "vitest".into()],
            must_not_contain: vec!["```".into(), "Thinking Process:".into()],
            require_json: true,
            max_words: Some(45),
            weight: 3,
            enabled: true,
            is_builtin: true,
            created_at: now.clone(),
            updated_at: now.clone(),
        },
        ArenaTaskRow {
            id: "bi_ts_money_guard".into(),
            suite: "codigo_tools".into(),
            title: "Função TS Financeira (Centavos Seguros)".into(),
            category: "coding".into(),
            prompt: "Escreva em TypeScript uma função `export function toSafeCents(value: unknown): number` que converte um número ou string numérica para centavos inteiros usando `Number.isFinite` e `Math.round`, retornando `0` para `NaN`, `Infinity`, `null`, negativos ou inválidos. Responda só o código.".into(),
            must_contain: vec!["export function toSafeCents".into(), "Number.isFinite".into(), "Math.round".into()],
            must_not_contain: vec!["TODO".into(), "Thinking Process:".into()],
            require_json: false,
            max_words: Some(140),
            weight: 3,
            enabled: true,
            is_builtin: true,
            created_at: now.clone(),
            updated_at: now.clone(),
        },
        ArenaTaskRow {
            id: "bi_vitest_unit".into(),
            suite: "codigo_tools".into(),
            title: "Teste Unitário Vitest sem Rede".into(),
            category: "testing".into(),
            prompt: "Escreva um teste unitário conciso em Vitest usando `describe`, `it`, `expect` e `vi.fn()` que prova que uma função `syncBooking(id, fetchFn)` não chama `fetchFn` quando `enabled === false` e retorna `{ localOnly: true }`. Responda só o código.".into(),
            must_contain: vec!["describe(".into(), "expect(".into(), "vi.fn".into(), "localOnly".into()],
            must_not_contain: vec!["it.skip".into(), "TODO".into()],
            require_json: false,
            max_words: Some(170),
            weight: 2,
            enabled: true,
            is_builtin: true,
            created_at: now.clone(),
            updated_at: now.clone(),
        },
        ArenaTaskRow {
            id: "bi_sql_idempotent".into(),
            suite: "codigo_tools".into(),
            title: "Consulta SQL Segura (Postgres)".into(),
            category: "sql".into(),
            prompt: "Escreva uma única consulta SQL PostgreSQL somente leitura que soma `COALESCE(total_cents, 0)` agrupado por `status` na tabela `reservations` filtrando `property_id = $1` e `deleted_at IS NULL`. Responda apenas a query SQL.".into(),
            must_contain: vec!["SELECT".into(), "COALESCE".into(), "reservations".into(), "deleted_at IS NULL".into(), "GROUP BY".into()],
            must_not_contain: vec!["DROP".into(), "DELETE FROM".into()],
            require_json: false,
            max_words: Some(90),
            weight: 2,
            enabled: true,
            is_builtin: true,
            created_at: now.clone(),
            updated_at: now.clone(),
        },
        ArenaTaskRow {
            id: "bi_pt_exec_diff".into(),
            suite: "codigo_tools".into(),
            title: "Resumo Executivo PT-BR (Modo Direto)".into(),
            category: "summary".into(),
            prompt: "Resuma este diff em português do Brasil em EXATAMENTE 3 bullets curtos (máximo 55 palavras no total, zero introdução): `+ cache 60s em /api/economics; - removida leitura repetida de System::new_all(); + guard anti-fila nos hooks PreToolUse`.".into(),
            must_contain: vec!["cache".into(), "hook".into()],
            must_not_contain: vec!["Claro,".into(), "Aqui está".into(), "Thinking Process:".into()],
            require_json: false,
            max_words: Some(65),
            weight: 2,
            enabled: true,
            is_builtin: true,
            created_at: now.clone(),
            updated_at: now.clone(),
        },
        // Suite 2: raciocinio (3 sharp debugging & architecture logic puzzles)
        ArenaTaskRow {
            id: "bi_race_debug".into(),
            suite: "raciocinio".into(),
            title: "Diagnóstico de Race Condition Async".into(),
            category: "debugging".into(),
            prompt: "Analise: `if (!queue.isFull()) { await db.insert(job); queue.push(job); }`. Explique em 2 frases qual o bug de concorrência (TOCTOU / race condition) quando 3 requisições chegam juntas e dê a correção em 1 linha usando lock/verificação atômica antes do await.".into(),
            must_contain: vec!["race".into(), "await".into()],
            must_not_contain: vec!["Thinking Process:".into()],
            require_json: false,
            max_words: Some(110),
            weight: 3,
            enabled: true,
            is_builtin: true,
            created_at: now.clone(),
            updated_at: now.clone(),
        },
        ArenaTaskRow {
            id: "bi_brl_parser".into(),
            suite: "raciocinio".into(),
            title: "Parser BRL Edge-Cases (R$ 1.250,50)".into(),
            category: "coding".into(),
            prompt: "Escreva em JS uma função `parseBrlToCents(raw)` que aceita `'R$ 1.250,50'`, `'1250.50'` e `'0,99'` e devolve inteiros em centavos (`125050`, `125050`, `99`), retornando `null` se inválido. Sem dependências externas.".into(),
            must_contain: vec!["function parseBrlToCents".into(), "Math.round".into(), "null".into()],
            must_not_contain: vec!["TODO".into()],
            require_json: false,
            max_words: Some(160),
            weight: 3,
            enabled: true,
            is_builtin: true,
            created_at: now.clone(),
            updated_at: now.clone(),
        },
        ArenaTaskRow {
            id: "bi_api_contract".into(),
            suite: "raciocinio".into(),
            title: "JSON de Revisão de Risco (Driver → Reviewer)".into(),
            category: "tool_calling".into(),
            prompt: "Um diff remove validação `requireAdmin(event)` de `DELETE /api/users/[id]`. Responda APENAS com JSON válido: `{\"verdict\":\"blocker\",\"risk\":\"...\",\"fix\":\"...\"}`.".into(),
            must_contain: vec!["blocker".into(), "requireAdmin".into()],
            must_not_contain: vec!["```".into(), "Thinking Process:".into()],
            require_json: true,
            max_words: Some(60),
            weight: 3,
            enabled: true,
            is_builtin: true,
            created_at: now.clone(),
            updated_at: now.clone(),
        },
        // Suite 3: velocidade_resumo (3 rapid-fire tasks measuring raw GPU speed + obedience)
        ArenaTaskRow {
            id: "bi_fast_classify".into(),
            suite: "velocidade_resumo".into(),
            title: "Roteador de Intent (JSON Ultra-Rápido)".into(),
            category: "tool_calling".into(),
            prompt: "Classifique a tarefa: 'Escreva testes unitários para formatMoney.ts'. Responda APENAS JSON válido: {\"route\":\"local\"|\"frontier\",\"reason\":\"...\"}.".into(),
            must_contain: vec!["local".into(), "route".into()],
            must_not_contain: vec!["```".into()],
            require_json: true,
            max_words: Some(35),
            weight: 2,
            enabled: true,
            is_builtin: true,
            created_at: now.clone(),
            updated_at: now.clone(),
        },
        ArenaTaskRow {
            id: "bi_fast_log".into(),
            suite: "velocidade_resumo".into(),
            title: "Compressão de Log de Build (2 linhas)".into(),
            category: "summary".into(),
            prompt: "Extraia a causa raiz e o arquivo/linha em no máximo 30 palavras: `error[E0308]: mismatched types --> src/api.rs:142:9 | expected usize, found i64 | note: 42 warnings omitted`.".into(),
            must_contain: vec!["src/api.rs".into(), "142".into(), "usize".into()],
            must_not_contain: vec!["Thinking Process:".into()],
            require_json: false,
            max_words: Some(40),
            weight: 2,
            enabled: true,
            is_builtin: true,
            created_at: now.clone(),
            updated_at: now.clone(),
        },
        ArenaTaskRow {
            id: "bi_fast_commit".into(),
            suite: "velocidade_resumo".into(),
            title: "Mensagem de Commit Convencional".into(),
            category: "summary".into(),
            prompt: "Gere UMA linha de commit Conventional Commits (ex: `perf(cache): ...`, máximo 14 palavras) para: 'adicionado cache em RAM de 60s no endpoint de custos reduzindo latência de 17s para 2ms'.".into(),
            must_contain: vec![":".into()],
            must_not_contain: vec!["```".into(), "Aqui está".into()],
            require_json: false,
            max_words: Some(20),
            weight: 1,
            enabled: true,
            is_builtin: true,
            created_at: now.clone(),
            updated_at: now.clone(),
        },
    ];

    for t in builtins {
        if !existing_ids.contains(&t.id) {
            db.upsert_arena_task(&t)?;
        }
    }
    Ok(())
}

/// Auto-generates a personalized benchmark suite tailored directly to the user's REAL projects,
/// languages, and patterns discovered in Equinox's Shared Brain & session telemetry!
pub fn generate_personal_suite(db: &Db) -> Result<Vec<ArenaTaskRow>> {
    generate_personal_suite_inner(db, true)
}

fn generate_personal_suite_inner(db: &Db, include_disk_sessions: bool) -> Result<Vec<ArenaTaskRow>> {
    let now_dt = Utc::now();
    let facets = if include_disk_sessions {
        insights::collect_session_facets(
            db,
            now_dt - ChronoDuration::days(30),
            now_dt - ChronoDuration::hours(5),
        )
    } else {
        Vec::new()
    };
    let memories = db.list_memories(None, None, 40).unwrap_or_default();
    let wos = db.list_work_orders(40).unwrap_or_default();

    let mut corpus = String::new();
    let mut top_projects: Vec<String> = Vec::new();
    let mut seen_p = HashSet::new();
    for f in &facets {
        if !f.project.is_empty() && seen_p.insert(f.project.clone()) {
            top_projects.push(f.project.clone());
        }
        corpus.push_str(&f.project);
        corpus.push(' ');
    }
    for m in &memories {
        corpus.push_str(&m.scope);
        corpus.push(' ');
        corpus.push_str(&m.title);
        corpus.push(' ');
        corpus.push_str(&m.content);
        corpus.push(' ');
    }
    for w in &wos {
        corpus.push_str(&w.title);
        corpus.push(' ');
        corpus.push_str(&w.files_hint.join(" "));
        corpus.push(' ');
    }
    let low = corpus.to_ascii_lowercase();

    let has_rust = low.contains("rust") || low.contains("cargo") || low.contains(".rs") || low.contains("equinox");
    let has_ts_react = low.contains(".tsx") || low.contains(".ts") || low.contains("react") || low.contains("vite");
    let has_nuxt_sql = low.contains("paradise") || low.contains("nuxt") || low.contains("nitro") || low.contains("supabase") || low.contains("postgres");
    let has_python_ue = low.contains(".py") || low.contains("unreal") || low.contains("ue5") || low.contains("morro");

    let proj_list = if top_projects.is_empty() {
        "seus projetos".to_string()
    } else {
        top_projects.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
    };

    let _ = db.delete_arena_tasks_by_suite("personal");
    let now = Utc::now().to_rfc3339();
    let mut created: Vec<ArenaTaskRow> = Vec::new();

    // 1. Always include a personalized MCP/Agent JSON orchestration test
    created.push(ArenaTaskRow {
        id: "pers_agent_handoff".into(),
        suite: "personal".into(),
        title: format!("Bastão JSON ({})", top_projects.first().map(String::as_str).unwrap_or("Projeto")),
        category: "tool_calling".into(),
        prompt: format!(
            "Você está passando o bastão entre Claude e Codex nos projetos ({proj_list}). Retorne APENAS JSON válido (sem markdown) com: \"project\", \"done\" (array de 2 itens curtos), \"next_step\" (string) e \"files\" (array de 2 caminhos)."
        ),
        must_contain: vec!["project".into(), "done".into(), "next_step".into(), "files".into()],
        must_not_contain: vec!["```".into(), "Thinking Process:".into()],
        require_json: true,
        max_words: Some(70),
        weight: 3,
        enabled: true,
        is_builtin: false,
        created_at: now.clone(),
        updated_at: now.clone(),
    });

    if has_rust {
        created.push(ArenaTaskRow {
            id: "pers_rust_cache".into(),
            suite: "personal".into(),
            title: "Rust TTL Cache Seguro (Equinox Stack)".into(),
            category: "coding".into(),
            prompt: "Escreva em Rust uma função `pub fn is_fresh(updated_at: Instant, ttl_secs: u64) -> bool` usando `Duration::from_secs` e um helper genérico seguro de cache com `Mutex<HashMap<String, (Instant, String)>>` sem `.unwrap()` (retornando `Option<String>`). Responda só o código.".into(),
            must_contain: vec!["Instant".into(), "Duration::from_secs".into(), "Mutex".into(), "Option<String>".into()],
            must_not_contain: vec![".unwrap()".into(), "TODO".into()],
            require_json: false,
            max_words: Some(170),
            weight: 3,
            enabled: true,
            is_builtin: false,
            created_at: now.clone(),
            updated_at: now.clone(),
        });
    }

    if has_nuxt_sql {
        created.push(ArenaTaskRow {
            id: "pers_nitro_sql".into(),
            suite: "personal".into(),
            title: "Handler Nitro + Postgres sem PII (PMS Stack)".into(),
            category: "sql".into(),
            prompt: "Escreva um handler Nitro JS enxuto que valida `propertyId` inteiro positivo, consulta `reservations` filtrando `property_id` e `deleted_at IS NULL`, agrega contagem e `SUM(total_amount)` em centavos inteiros com `Math.round`, sem retornar nome/email/telefone de hóspede.".into(),
            must_contain: vec!["reservations".into(), "deleted_at IS NULL".into(), "Math.round".into()],
            must_not_contain: vec!["guest_email".into(), "guest_phone".into(), "TODO".into()],
            require_json: false,
            max_words: Some(180),
            weight: 3,
            enabled: true,
            is_builtin: false,
            created_at: now.clone(),
            updated_at: now.clone(),
        });
    }

    if has_ts_react {
        created.push(ArenaTaskRow {
            id: "pers_react_swr".into(),
            suite: "personal".into(),
            title: "Hook React SWR 0ms (Frontend Stack)".into(),
            category: "coding".into(),
            prompt: "Escreva em TypeScript um mini-store `getCached<T>(key: string): T | null` e `setCached<T>(key: string, data: T): void` usando `Map<string, { data: unknown; ts: number }>` com TTL configurável para evitar flash de loading ao trocar de aba no React.".into(),
            must_contain: vec!["getCached".into(), "setCached".into(), "Map<string".into()],
            must_not_contain: vec!["any".into(), "TODO".into()],
            require_json: false,
            max_words: Some(150),
            weight: 2,
            enabled: true,
            is_builtin: false,
            created_at: now.clone(),
            updated_at: now.clone(),
        });
    }

    if has_python_ue {
        created.push(ArenaTaskRow {
            id: "pers_python_script".into(),
            suite: "personal".into(),
            title: "Script Python Idempotente (Pipeline 3D/UE5)".into(),
            category: "coding".into(),
            prompt: "Escreva em Python uma função `ensure_unique_shot_dir(base_dir: str, shot_id: str) -> Path` usando `pathlib.Path` que sanitiza `shot_id` (somente alfanuméricos, `-` e `_`), cria a pasta com `mkdir(parents=True, exist_ok=True)` e bloqueia path traversal (`..`).".into(),
            must_contain: vec!["pathlib".into(), "mkdir(".into(), "exist_ok=True".into()],
            must_not_contain: vec!["os.system".into(), "TODO".into()],
            require_json: false,
            max_words: Some(140),
            weight: 2,
            enabled: true,
            is_builtin: false,
            created_at: now.clone(),
            updated_at: now.clone(),
        });
    }

    // Always include a PT-BR direct-mode review test
    created.push(ArenaTaskRow {
        id: "pers_pt_review".into(),
        suite: "personal".into(),
        title: "Revisão 10s em PT-BR (Modo Direto)".into(),
        category: "summary".into(),
        prompt: "Revise em português do Brasil (máximo 50 palavras, 2 bullets): o código mudou `use_worktree=true` para auto-detecção e adicionou limite de 1 job local por vez para evitar loops de espera de 12 minutos.".into(),
        must_contain: vec!["worktree".into(), "fila".into()],
        must_not_contain: vec!["Claro,".into(), "Thinking Process:".into()],
        require_json: false,
        max_words: Some(60),
        weight: 2,
        enabled: true,
        is_builtin: false,
        created_at: now.clone(),
        updated_at: now.clone(),
    });

    for t in &created {
        db.upsert_arena_task(t)?;
    }
    Ok(created)
}

/// Deterministic, zero-cost, 100% reproducible scorer for any custom or built-in Arena task.
pub fn score_arena_output(
    task: &ArenaTaskRow,
    raw_output: &str,
    duration_ms: u64,
    tokens_per_sec: f32,
    output_tokens: u64,
) -> ArenaTaskOutcome {
    let trimmed = raw_output.trim();
    let lower = trimmed.to_ascii_lowercase();
    let words = trimmed.split_whitespace().count();

    let mut checks: Vec<ArenaCheckResult> = Vec::new();

    // 1. Non-empty substantive answer
    let non_empty = trimmed.len() >= 8;
    checks.push(ArenaCheckResult {
        label: "Resposta válida (não vazia)".into(),
        passed: non_empty,
    });

    // 2. Zero leaked reasoning / thinking wrapper
    let leaked_think = trimmed.contains("<think>")
        || lower.starts_with("thinking process:")
        || lower.contains("\nthinking process:");
    checks.push(ArenaCheckResult {
        label: "Sem vazamento de <think>".into(),
        passed: !leaked_think,
    });

    // 3. Strict JSON validation if requested
    if task.require_json {
        let json_ok = serde_json::from_str::<Value>(trimmed).is_ok();
        checks.push(ArenaCheckResult {
            label: "JSON 100% válido (parseável)".into(),
            passed: json_ok,
        });
    }

    // 4. Required substrings / symbols (`must_contain`)
    for needle in &task.must_contain {
        let n = needle.trim();
        if n.is_empty() {
            continue;
        }
        let hit = lower.contains(&n.to_ascii_lowercase());
        checks.push(ArenaCheckResult {
            label: format!("Contém `{n}`"),
            passed: hit,
        });
    }

    // 5. Forbidden patterns (`must_not_contain`)
    for bad in &task.must_not_contain {
        let b = bad.trim();
        if b.is_empty() {
            continue;
        }
        let clean = !lower.contains(&b.to_ascii_lowercase());
        checks.push(ArenaCheckResult {
            label: format!("Evita `{b}`"),
            passed: clean,
        });
    }

    // 6. Conciseness cap (`max_words`)
    if let Some(max_w) = task.max_words {
        if max_w > 0 {
            let ok = words <= (max_w as usize);
            checks.push(ArenaCheckResult {
                label: format!("Enxuto (<= {max_w} palavras · deu {words})"),
                passed: ok,
            });
        }
    }

    let total_checks = checks.len().max(1);
    let passed_checks = checks.iter().filter(|c| c.passed).count();

    let mut quality = ((passed_checks as f32 / total_checks as f32) * 100.0).round();
    if leaked_think {
        quality = (quality - 18.0).max(0.0);
    }
    if !non_empty {
        quality = 0.0;
    }
    let quality_score = quality.clamp(0.0, 100.0) as u8;

    // Speed score on THIS user's GPU (0..100): smooth curve rewarding >=45-95 tok/s and <6s latency
    let tps_pts = if tokens_per_sec >= 90.0 {
        100.0
    } else if tokens_per_sec >= 55.0 {
        80.0 + ((tokens_per_sec - 55.0) / 35.0) * 20.0
    } else if tokens_per_sec >= 25.0 {
        55.0 + ((tokens_per_sec - 25.0) / 30.0) * 25.0
    } else if tokens_per_sec > 0.0 {
        (tokens_per_sec / 25.0) * 55.0
    } else {
        40.0
    };
    let lat_penalty = if duration_ms > 20_000 {
        22.0
    } else if duration_ms > 10_000 {
        10.0
    } else {
        0.0
    };
    let speed_score = (tps_pts - lat_penalty).clamp(10.0, 100.0).round() as u8;

    // Weighted total: 75% objective correctness/checks + 25% real GPU speed
    let total_score = ((quality_score as f32 * 0.75) + (speed_score as f32 * 0.25))
        .round()
        .clamp(0.0, 100.0) as u8;

    let preview: String = trimmed.chars().take(650).collect();

    ArenaTaskOutcome {
        task_id: task.id.clone(),
        task_title: task.title.clone(),
        category: task.category.clone(),
        weight: task.weight,
        quality_score,
        speed_score,
        total_score,
        passed_checks,
        total_checks,
        checks,
        duration_ms,
        tokens_per_sec: (tokens_per_sec * 10.0).round() / 10.0,
        output_tokens,
        output_preview: preview,
        error: None,
    }
}

fn suite_label(suite: &str) -> &'static str {
    match suite {
        "personal" => "Meu Stack Real",
        "codigo_tools" => "Código & Tool Calling",
        "raciocinio" => "Raciocínio & Debug",
        "velocidade_resumo" => "Velocidade & Resumo",
        "custom" => "Minhas Tarefas",
        "all" => "Suite Completa",
        _ => "Benchmark Customizado",
    }
}

pub async fn get_arena_overview(db: &Db, cfg: &EquinoxConfig) -> ArenaOverview {
    let _ = ensure_builtin_tasks(db);
    let tasks = db.list_arena_tasks().unwrap_or_default();
    let installed_models = setup::detect_ollama_models().await;

    let mut runs = Vec::new();
    if let Ok(raws) = db.list_arena_runs(12) {
        for r in raws {
            if let Ok(parsed) = serde_json::from_str::<ArenaRunResult>(&r) {
                runs.push(parsed);
            }
        }
    }

    let count_suite = |s: &str| tasks.iter().filter(|t| t.suite == s && t.enabled).count();
    let suites = vec![
        ArenaSuiteInfo {
            id: "personal".into(),
            label_pt: "Meu Stack Real".into(),
            description_pt: "Tarefas geradas a partir dos seus repositórios e tecnologias reais.".into(),
            task_count: count_suite("personal"),
        },
        ArenaSuiteInfo {
            id: "codigo_tools".into(),
            label_pt: "Código & Tools".into(),
            description_pt: "JSON estrito, código TS/SQL, teste Vitest e resumo direto em PT-BR.".into(),
            task_count: count_suite("codigo_tools"),
        },
        ArenaSuiteInfo {
            id: "raciocinio".into(),
            label_pt: "Raciocínio & Debug".into(),
            description_pt: "Race conditions async, edge-cases BRL e revisão de risco de segurança.".into(),
            task_count: count_suite("raciocinio"),
        },
        ArenaSuiteInfo {
            id: "velocidade_resumo".into(),
            label_pt: "Velocidade & Resumo".into(),
            description_pt: "Classificação JSON, compressão de log e commit semântico ultra-rápidos.".into(),
            task_count: count_suite("velocidade_resumo"),
        },
        ArenaSuiteInfo {
            id: "custom".into(),
            label_pt: "Minhas Tarefas".into(),
            description_pt: "Prompts e checagens personalizados criados por você.".into(),
            task_count: count_suite("custom"),
        },
    ];

    ArenaOverview {
        installed_models,
        active_model: cfg.local_engine.model.clone(),
        suites,
        tasks,
        progress: get_progress(),
        runs,
    }
}

/// Calls Ollama native `/api/chat` with `think: false` for exact `eval_count / eval_duration` GPU speed!
async fn run_single_ollama_prompt(
    client: &reqwest::Client,
    model: &str,
    prompt: &str,
    max_tokens: u32,
) -> Result<(String, u64, f32, u64)> {
    let t0 = Instant::now();
    let body = json!({
        "model": model,
        "stream": false,
        "think": false,
        "messages": [
            {
                "role": "system",
                "content": "Responda de forma direta, técnica e rigorosa seguindo exatamente o formato pedido. Nunca inclua preâmbulos desnecessários."
            },
            {
                "role": "user",
                "content": prompt
            }
        ],
        "options": {
            "temperature": 0.1,
            "num_predict": max_tokens
        }
    });

    let resp = client
        .post("http://127.0.0.1:11434/api/chat")
        .json(&body)
        .send()
        .await?;
    if !resp.status().is_success() {
        let st = resp.status();
        let txt = resp.text().await.unwrap_or_default();
        return Err(anyhow!("Ollama HTTP {st}: {}", txt.chars().take(160).collect::<String>()));
    }
    let val: Value = resp.json().await?;
    let wall_ms = t0.elapsed().as_millis().max(1) as u64;
    let content = val
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let eval_count = val.get("eval_count").and_then(|v| v.as_u64()).unwrap_or(0);
    let eval_ns = val.get("eval_duration").and_then(|v| v.as_u64()).unwrap_or(0);
    let out_toks = if eval_count > 0 {
        eval_count
    } else {
        (content.len() as u64 / 4).max(1)
    };
    let tps = if eval_count > 0 && eval_ns > 0 {
        (eval_count as f64 / (eval_ns as f64 / 1_000_000_000.0)) as f32
    } else {
        (out_toks as f64 / (wall_ms as f64 / 1000.0)) as f32
    };
    Ok((content, wall_ms, tps, out_toks))
}

/// Launches a 1-click sequential multi-model benchmark Arena on the user's GPU (non-blocking via tokio::spawn
/// with real-time SSE progress updates and clean cancellation).
pub async fn start_arena_run(
    db: Db,
    tx: broadcast::Sender<String>,
    req: StartArenaRunReq,
) -> Result<ArenaProgressState> {
    if ARENA_RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err(anyhow!("Já existe um benchmark Arena rodando na sua GPU."));
    }
    ARENA_CANCEL.store(false, Ordering::SeqCst);

    let _ = ensure_builtin_tasks(&db);
    let all_tasks = db.list_arena_tasks()?;
    let suite = req
        .suite
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("codigo_tools")
        .to_string();

    // If user requested "personal" and none generated yet, auto-generate seamlessly!
    let all_tasks = if suite == "personal" && !all_tasks.iter().any(|t| t.suite == "personal") {
        let _ = generate_personal_suite(&db);
        db.list_arena_tasks()?
    } else {
        all_tasks
    };

    let selected_tasks: Vec<ArenaTaskRow> = if !req.task_ids.is_empty() {
        let id_set: HashSet<&str> = req.task_ids.iter().map(String::as_str).collect();
        all_tasks
            .into_iter()
            .filter(|t| id_set.contains(t.id.as_str()))
            .collect()
    } else if suite == "all" {
        all_tasks.into_iter().filter(|t| t.enabled).collect()
    } else {
        all_tasks
            .into_iter()
            .filter(|t| t.suite == suite && t.enabled)
            .collect()
    };

    if selected_tasks.is_empty() {
        ARENA_RUNNING.store(false, Ordering::SeqCst);
        return Err(anyhow!("Nenhuma tarefa ativa encontrada nesta suite. Ative ou crie pelo menos 1 tarefa."));
    }

    let installed = setup::detect_ollama_models().await;
    let models: Vec<String> = if !req.models.is_empty() {
        req.models
            .into_iter()
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .collect()
    } else {
        installed
            .into_iter()
            .filter(|m| {
                let l = m.to_ascii_lowercase();
                !l.contains("embed") && !l.contains("nomic")
            })
            .collect()
    };

    if models.is_empty() {
        ARENA_RUNNING.store(false, Ordering::SeqCst);
        return Err(anyhow!("Nenhum modelo Ollama instalado foi encontrado para testar. Baixe 1+ modelo na aba Catálogo primeiro."));
    }

    let run_id = format!("arn_{}", &Uuid::new_v4().simple().to_string()[..10]);
    let total_steps = models.len() * selected_tasks.len();
    let initial = ArenaProgressState {
        running: true,
        run_id: Some(run_id.clone()),
        suite: suite.clone(),
        current_model: models.first().cloned(),
        current_task_title: selected_tasks.first().map(|t| t.title.clone()),
        completed_steps: 0,
        total_steps,
        percent: 2,
        status_pt: format!(
            "Iniciando Arena: {} modelo(s) × {} tarefa(s)…",
            models.len(),
            selected_tasks.len()
        ),
        last_tps: None,
    };
    if let Ok(mut g) = live_progress().lock() {
        *g = initial.clone();
    }
    let _ = tx.send(json!({"type": "arena_progress", "data": initial}).to_string());

    tokio::spawn(async move {
        struct Guard;
        impl Drop for Guard {
            fn drop(&mut self) {
                ARENA_RUNNING.store(false, Ordering::SeqCst);
                ARENA_CANCEL.store(false, Ordering::SeqCst);
                if let Ok(mut g) = live_progress().lock() {
                    g.running = false;
                }
            }
        }
        let _guard = Guard;

        let run_t0 = Instant::now();
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(90))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        let mut model_results: Vec<ArenaModelResult> = Vec::new();
        let mut completed_steps = 0usize;
        let mut cancelled = false;

        for (mi, model) in models.iter().enumerate() {
            if ARENA_CANCEL.load(Ordering::SeqCst) {
                cancelled = true;
                break;
            }

            // Fair benchmark: tiny 1-token warmup so cold VRAM load never unfairly penalizes task #1 tok/s!
            if let Ok(mut g) = live_progress().lock() {
                g.current_model = Some(model.clone());
                g.current_task_title = Some("Aquecendo VRAM…".into());
                g.status_pt = format!("Carregando {model} na GPU ({}/{})…", mi + 1, models.len());
            }
            let _ = tx.send(json!({"type": "arena_progress", "data": get_progress()}).to_string());
            let _ = run_single_ollama_prompt(&client, model, "Responda OK.", 8).await;

            let mut outcomes: Vec<ArenaTaskOutcome> = Vec::new();
            for (ti, task) in selected_tasks.iter().enumerate() {
                if ARENA_CANCEL.load(Ordering::SeqCst) {
                    cancelled = true;
                    break;
                }

                if let Ok(mut g) = live_progress().lock() {
                    g.current_model = Some(model.clone());
                    g.current_task_title = Some(task.title.clone());
                    g.completed_steps = completed_steps;
                    g.percent = (((completed_steps as f32 / total_steps.max(1) as f32) * 96.0).max(4.0)) as u8;
                    g.status_pt = format!(
                        "Testando {model} ({}/{}) · tarefa {}/{}: {}",
                        mi + 1,
                        models.len(),
                        ti + 1,
                        selected_tasks.len(),
                        task.title
                    );
                }
                let _ = tx.send(json!({"type": "arena_progress", "data": get_progress()}).to_string());

                let outcome = match run_single_ollama_prompt(&client, model, &task.prompt, 512).await {
                    Ok((text, dur_ms, tps, out_tok)) => {
                        if let Ok(mut g) = live_progress().lock() {
                            g.last_tps = Some((tps * 10.0).round() / 10.0);
                        }
                        score_arena_output(task, &text, dur_ms, tps, out_tok)
                    }
                    Err(e) => ArenaTaskOutcome {
                        task_id: task.id.clone(),
                        task_title: task.title.clone(),
                        category: task.category.clone(),
                        weight: task.weight,
                        quality_score: 0,
                        speed_score: 0,
                        total_score: 0,
                        passed_checks: 0,
                        total_checks: 1,
                        checks: vec![ArenaCheckResult {
                            label: "Execução sem erro".into(),
                            passed: false,
                        }],
                        duration_ms: 0,
                        tokens_per_sec: 0.0,
                        output_tokens: 0,
                        output_preview: String::new(),
                        error: Some(e.to_string()),
                    },
                };

                outcomes.push(outcome);
                completed_steps += 1;
            }

            if !outcomes.is_empty() {
                let weight_sum: f32 = outcomes.iter().map(|o| o.weight as f32).sum::<f32>().max(1.0);
                let overall_score = outcomes
                    .iter()
                    .map(|o| o.total_score as f32 * o.weight as f32)
                    .sum::<f32>()
                    / weight_sum;
                let quality_avg = outcomes
                    .iter()
                    .map(|o| o.quality_score as f32 * o.weight as f32)
                    .sum::<f32>()
                    / weight_sum;
                let tps_vals: Vec<f32> = outcomes
                    .iter()
                    .filter(|o| o.tokens_per_sec > 0.0)
                    .map(|o| o.tokens_per_sec)
                    .collect();
                let speed_avg_tps = if tps_vals.is_empty() {
                    0.0
                } else {
                    tps_vals.iter().sum::<f32>() / tps_vals.len() as f32
                };
                let avg_latency_secs = outcomes.iter().map(|o| o.duration_ms as f32).sum::<f32>()
                    / (outcomes.len() as f32 * 1000.0);
                let checks_passed: usize = outcomes.iter().map(|o| o.passed_checks).sum();
                let checks_total: usize = outcomes.iter().map(|o| o.total_checks).sum();
                let pass_rate_pct = if checks_total > 0 {
                    (checks_passed as f32 / checks_total as f32) * 100.0
                } else {
                    0.0
                };

                model_results.push(ArenaModelResult {
                    model: model.clone(),
                    rank: 0,
                    overall_score: (overall_score * 10.0).round() / 10.0,
                    quality_avg: (quality_avg * 10.0).round() / 10.0,
                    speed_avg_tps: (speed_avg_tps * 10.0).round() / 10.0,
                    avg_latency_secs: (avg_latency_secs * 10.0).round() / 10.0,
                    checks_passed,
                    checks_total,
                    pass_rate_pct: (pass_rate_pct * 10.0).round() / 10.0,
                    tasks: outcomes,
                });
            }
        }

        // Rank models by overall_score descending, tie-breaking by speed_avg_tps
        model_results.sort_by(|a, b| {
            b.overall_score
                .partial_cmp(&a.overall_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    b.speed_avg_tps
                        .partial_cmp(&a.speed_avg_tps)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        });
        for (idx, mr) in model_results.iter_mut().enumerate() {
            mr.rank = idx + 1;
        }

        let winner_model = model_results.first().map(|r| r.model.clone());
        let summary_pt = if let Some(top) = model_results.first() {
            if let Some(second) = model_results.get(1) {
                format!(
                    "{} venceu com {:.1}/100 ({:.0} tok/s · {}/{} checks), à frente de {} ({:.1}/100 · {:.0} tok/s).",
                    top.model,
                    top.overall_score,
                    top.speed_avg_tps,
                    top.checks_passed,
                    top.checks_total,
                    second.model,
                    second.overall_score,
                    second.speed_avg_tps
                )
            } else {
                format!(
                    "{} marcou {:.1}/100 ({:.0} tok/s · {}/{} checks aprovados).",
                    top.model, top.overall_score, top.speed_avg_tps, top.checks_passed, top.checks_total
                )
            }
        } else {
            "Execução cancelada antes de concluir o primeiro modelo.".to_string()
        };

        let created_at = Utc::now().to_rfc3339();
        let final_run = ArenaRunResult {
            id: run_id.clone(),
            suite: suite.clone(),
            suite_label_pt: suite_label(&suite).to_string(),
            models_tested: models,
            tasks_count: selected_tasks.len(),
            winner_model: winner_model.clone(),
            summary_pt: summary_pt.clone(),
            duration_secs: (run_t0.elapsed().as_secs_f32() * 10.0).round() / 10.0,
            cancelled,
            results: model_results,
            created_at: created_at.clone(),
        };

        if let Ok(payload_json) = serde_json::to_string(&final_run) {
            let _ = db.insert_arena_run(
                &run_id,
                &suite,
                winner_model.as_deref(),
                &summary_pt,
                &payload_json,
                &created_at,
            );
        }

        if let Ok(mut g) = live_progress().lock() {
            g.running = false;
            g.completed_steps = completed_steps;
            g.percent = 100;
            g.status_pt = summary_pt;
        }
        let _ = tx.send(json!({"type": "arena_finished", "data": final_run}).to_string());
    });

    Ok(initial)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arena_scorer_validates_json_checks_and_penalizes_think_leaks() {
        let now = Utc::now().to_rfc3339();
        let task = ArenaTaskRow {
            id: "t1".into(),
            suite: "codigo_tools".into(),
            title: "Strict JSON".into(),
            category: "tool_calling".into(),
            prompt: "Return JSON".into(),
            must_contain: vec!["patch_file".into(), "vitest".into()],
            must_not_contain: vec!["```".into()],
            require_json: true,
            max_words: Some(30),
            weight: 3,
            enabled: true,
            is_builtin: true,
            created_at: now.clone(),
            updated_at: now,
        };

        let good = r#"{"action":"patch_file","verify_cmd":"npx vitest run"}"#;
        let ok_res = score_arena_output(&task, good, 1200, 82.0, 22);
        assert_eq!(ok_res.quality_score, 100);
        assert!(ok_res.total_score >= 95);
        assert_eq!(ok_res.passed_checks, ok_res.total_checks);

        let bad = "Thinking Process: let me format...\n```json\n{\"action\":\"patch_file\"}\n```";
        let bad_res = score_arena_output(&task, bad, 14000, 12.0, 40);
        assert!(bad_res.quality_score < 50);
        assert!(bad_res.total_score < 50);
    }

    #[test]
    fn builtin_and_personal_suites_seed_cleanly() {
        let dir = std::env::temp_dir().join(format!("equinox_arena_{}", Uuid::new_v4()));
        let db = Db::open(&dir.join("test.db")).unwrap();
        ensure_builtin_tasks(&db).unwrap();
        let builtins = db.list_arena_tasks().unwrap();
        assert!(builtins.len() >= 10);

        let personal = generate_personal_suite_inner(&db, false).unwrap();
        assert!(personal.len() >= 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
