#![recursion_limit = "256"]

mod active_economy;
mod adaptive;
mod agora;
mod api;
mod arena;
mod arena_verifier;
mod bootstrap;
mod brain;
mod catalog;
mod codemap;
mod config;
mod db;
mod economics;
mod filter;
mod hooks;
mod insights;
mod kaizen;
mod license;
mod llm;
mod master_relay;
mod mcp;
mod mcp_gateway;
mod model_intel;
mod notify;
mod ombro;
mod orchestrator;
mod portfolio;
mod profile_advisor;
mod providers;
mod remote;
mod review;
mod router;
mod scheduler;
mod setup;
mod telemetry;
mod telemetry_upload;
mod warm_cache;
mod wiki;
mod worker;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use config::EquinoxConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OnboardLocalEngine {
    Auto,
    Ollama,
    Magnitude,
}

impl OnboardLocalEngine {
    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ollama => "ollama",
            Self::Magnitude => "magnitude",
        }
    }
}
use db::Db;
use llm::LocalEngineManager;
use std::sync::Arc;
use tokio::sync::{RwLock, broadcast};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "equinox",
    version,
    about = "Equinox — Lean universal AI orchestration hub & local Harness² offload daemon"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the Equinox daemon, embedded Dashboard, MCP HTTP server, and Tiered Scheduler
    Serve {
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        port: Option<u16>,
        /// Automatically open the Dashboard in your browser (if already running, focuses browser and exits)
        #[arg(long)]
        open: bool,
    },
    /// Run MCP server over stdio (for Claude Code, Codex CLI, Gemini CLI / Antigravity)
    Mcp,
    /// Print hardware telemetry, local engine status, detected providers, and Meridian stats
    Status,
    /// Run a full self-check across hardware, local engine, MCP configs, DB, and disk space
    Doctor,
    /// Non-destructively import existing ~/.claude/scheduled-tasks and ~/.codex/automations
    ImportTasks,
    /// Print hardware-tuned Qwen4-35B-A3B PLE bootstrap commands and MCP wiring snippets
    BootstrapQwen4,
    /// Create a silent Desktop & Start Menu app shortcut (zero black terminal window)
    InstallShortcut,
    /// Fast deterministic PreToolUse / SessionStart / UserPromptSubmit hook enforcer for Antigravity, Claude Code, and Codex
    Hook {
        /// Hook lifecycle event: pre-tool | session-start | user-prompt
        event: String,
        /// Calling AI client: gemini | claude | codex
        #[arg(long, default_value = "gemini")]
        provider: String,
    },
    /// RTK-style deterministic CLI output token filter (<5ms, 0 GPU) for git/vitest/cargo/build commands
    Filter {
        #[arg(long, default_value = "claude")]
        provider: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },
    /// CLI-First: print compact Shared Brain + active leases + unread inbox (~0 Turn-0 MCP schema cost)
    Context {
        #[arg(long)]
        scope: Option<String>,
        #[arg(long, default_value = "cli")]
        provider: String,
    },
    /// CLI-First: print Equinox Ombro live status brief in 3 lines
    Ombro {
        #[arg(long)]
        gpu: bool,
    },
    /// CLI-First: acquire advisory file leases or list active leases
    Lease {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long, value_delimiter = ',')]
        files: Vec<String>,
        #[arg(long, default_value = "cli")]
        provider: String,
        #[arg(long, default_value_t = 30)]
        ttl: i64,
    },
    /// CLI-First: read or send asynchronous messages between Claude, Codex, and Gemini
    Inbox {
        #[arg(long, default_value = "all")]
        provider: String,
        #[arg(long)]
        to: Option<String>,
        #[arg(long)]
        subject: Option<String>,
        #[arg(long)]
        body: Option<String>,
        #[arg(long, default_value = "global")]
        project: String,
    },
    /// CLI-First: dispatch a Work Order to the running Equinox daemon (local GPU or peer CLI)
    Offload {
        #[arg(long)]
        title: String,
        #[arg(long)]
        spec: String,
        #[arg(long)]
        repo: String,
        #[arg(long, default_value = "local")]
        engine: String,
        #[arg(long)]
        verify: Option<String>,
        #[arg(long, default_value = "cli")]
        by: String,
        /// Wait up to 150s for the local GPU work order to finish and print final status + summary
        #[arg(long)]
        wait: bool,
    },
    /// CLI-First: Master Cross-Provider Session Spawner (launch Claude, Codex, Antigravity/Gemini, or Local GPU)
    Spawn {
        #[arg(long)]
        to: String,
        #[arg(long)]
        repo: String,
        #[arg(long)]
        title: String,
        #[arg(long)]
        prompt: String,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, default_value = "cli")]
        by: String,
        #[arg(long)]
        keep_listening: bool,
    },
    /// CLI-First: capture a structured cross-provider session handoff (git branch + diff-stat)
    Handoff {
        #[arg(long)]
        project: String,
        #[arg(long)]
        repo: String,
        #[arg(long, default_value = "cli")]
        from: String,
        #[arg(long, default_value = "any")]
        to: String,
        #[arg(long)]
        summary: String,
        #[arg(long, default_value = "Continuar próxima etapa")]
        next: String,
    },
    /// Semantic Code Cartographer (<150ms, 0 GPU): writes compact .equinox/map.md with file:line symbols
    Map {
        #[arg(default_value = ".")]
        repo: String,
    },
    /// Serena-style symbol search: jump directly to exact file:line without reading whole files
    Symbol {
        query: String,
        #[arg(long, default_value = ".")]
        repo: String,
        #[arg(long, default_value_t = 12)]
        limit: usize,
    },
    /// Karpathy-style LLM Wiki compiler: generates .equinox/wiki/{index,architecture,decisions,gotchas,log}.md
    Wiki {
        #[arg(default_value = ".")]
        repo: String,
        #[arg(long)]
        gpu: bool,
    },
    /// Generate a 3-bullet Executive Review Card or a 2-peer Adversarial Council review for uncommitted git diff
    Review {
        #[arg(default_value = ".")]
        repo: String,
        #[arg(long, default_value = "local")]
        engine: String,
        /// Run independent multi-provider read-only Adversarial Council review (excludes --author)
        #[arg(long)]
        council: bool,
        /// Author provider to exclude from the Adversarial Council (claude | codex | gemini)
        #[arg(long)]
        author: Option<String>,
        /// Force local GPU only (never transmit diff to external subscription CLIs)
        #[arg(long)]
        local_only: bool,
    },
    /// Offline zero-token pre-commit guard: blocks added secrets, destructive SQL, and test-weakening (.skip/.only/@ts-ignore); supports `install`/`uninstall`
    Guard {
        /// Optional sub-action (`install` | `uninstall`) or repository path (default `.`)
        #[arg(default_value = ".")]
        target: String,
        /// Repository path when using `equinox guard install [repo]` or `equinox guard uninstall [repo]`
        #[arg(default_value = ".")]
        repo: String,
        /// Check only staged changes (`git diff --cached`, used by git pre-commit hooks)
        #[arg(long)]
        staged: bool,
    },
    /// Zero-friction onboarding: detect Claude/Codex/Gemini + GPU, preview changes, and connect MCP safely with backups
    Onboard {
        /// Apply MCP connections (default without --apply is a safe dry-run preview)
        #[arg(long)]
        apply: bool,
        /// Minimal-footprint mode: register MCP server only (skip PreToolUse hooks and CLAUDE.md/AGENTS.md/GEMINI.md edits)
        #[arg(long)]
        mcp_only: bool,
        /// Optional local engine preset (`auto` | `ollama` | `magnitude`) — never auto-runs remote shell installers
        #[arg(long, value_enum)]
        local_engine: Option<OnboardLocalEngine>,
    },
    /// Cleanly remove Equinox MCP entries and optionally restore pre-Equinox config backups
    Uninstall {
        /// Restore original .equinox.bak backups where available
        #[arg(long)]
        restore: bool,
    },
    /// AI Economics & ROI ledger ($): API-equivalent cost vs. subscriptions, savings, and per-project spend
    Cost {
        #[arg(long, default_value_t = 30)]
        days: u32,
    },
    /// Offline Ed25519 commercial binary license management (zero phone-home; MIT source is always free)
    License {
        #[command(subcommand)]
        action: Option<LicenseAction>,
    },
}

#[derive(Subcommand)]
enum LicenseAction {
    /// Print current license standing (Community/MIT, Active Updates, Perpetual Fallback, or SandboxTest)
    Status {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Verify and store an offline Ed25519 license key (reads from --stdin, --file, or EQUINOX_LICENSE_KEY to avoid argv leaks)
    Activate {
        /// Read license key from stdin (recommended: `echo "$KEY" | equinox license activate --stdin`)
        #[arg(long)]
        stdin: bool,
        /// Read license key from a file path
        #[arg(long)]
        file: Option<String>,
    },
    /// Remove the saved commercial license key and return to Community/Personal mode
    Clear,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    // Fast path for deterministic CLI hooks & read-only onboard/uninstall (NEVER creates ~/.equinox config/db unnecessarily!)
    if let Some(Commands::Hook { event, provider }) = cli.command {
        let code = hooks::run_hook_cli(&event, &provider);
        std::process::exit(code);
    }
    if let Some(Commands::Filter { provider, cmd }) = cli.command {
        let code = filter::run_filter_cli(&provider, &cmd);
        std::process::exit(code);
    }
    if let Some(Commands::Onboard {
        apply: false,
        mcp_only,
        local_engine,
    }) = cli.command
    {
        let report =
            setup::run_onboard_dry_run_cli(local_engine.map(OnboardLocalEngine::as_str), mcp_only)?;
        println!("{report}");
        return Ok(());
    }
    if let Some(Commands::Uninstall { restore }) = cli.command {
        let report = setup::run_uninstall_restore_cli(restore)?;
        println!("{report}");
        return Ok(());
    }

    let mut cfg = EquinoxConfig::load_or_init()?;

    match cli.command.unwrap_or(Commands::Serve {
        host: None,
        port: None,
        open: false,
    }) {
        Commands::Serve { host, port, open } => {
            telemetry_upload::install_panic_recorder();
            tracing_subscriber::fmt()
                .with_env_filter(
                    EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
                )
                .init();

            if let Some(h) = host {
                cfg.server.host = h;
            } else if cfg.remote.enabled && cfg.server.host == "127.0.0.1" {
                cfg.server.host = "0.0.0.0".to_string();
            }
            if let Some(p) = port {
                cfg.server.port = p;
            }

            let addr = format!("{}:{}", cfg.server.host, cfg.server.port);
            let url = format!("http://127.0.0.1:{}", cfg.server.port);

            // Single-instance check: if Equinox is already serving on this port, open browser and exit cleanly!
            let listener = match tokio::net::TcpListener::bind(&addr).await {
                Ok(l) => l,
                Err(_) => {
                    if open {
                        notify::open_in_browser(&url);
                        return Ok(());
                    }
                    anyhow::bail!("Equinox já está rodando em {url}. Abra no navegador ou use --port.");
                }
            };
            worker::mark_daemon_owns_queue();

            let db = Db::open(&EquinoxConfig::db_path())?;
            brain::seed_defaults_if_empty(&db)?;
            // Codex R35 P2 #7: Recover orphaned/abandoned Work Orders (e.g. `applying_pre -> succeeded`)
            // BEFORE reconciling adaptive trajectories so startup reconciliation never downgrades a
            // crashed `applying_pre` order to `first_pass_ok=0, gross_saved_usd=0`!
            if let Ok(reaped) = db.reap_orphaned_work_orders() {
                if reaped > 0 {
                    tracing::info!("Reaped {reaped} orphaned Work Order(s) left from a previous daemon session");
                }
            }
            if let Ok(reaped_runs) = db.reap_orphaned_task_runs() {
                if reaped_runs > 0 {
                    tracing::info!("Reaped {reaped_runs} orphaned scheduled Task Run(s) left from a previous daemon session");
                }
            }
            let reconciled = adaptive::reconcile_adaptive_trajectories_in_db(&db, &cfg);
            if reconciled > 0 {
                tracing::info!("Reconciled {reconciled} historical adaptive_trajectory row(s) to canonical accounting.");
            }
            if let Ok(cleared_wt) = db.clear_orphaned_scratch_worktrees() {
                if cleared_wt > 0 {
                    tracing::info!("Cleared {cleared_wt} orphaned scratch worktree badge(s) (repo and worktree deleted)");
                }
            }
            // M-07: Never blame the current primary model for unattributed legacy historical Work Orders!
            if let Ok(backfilled) = worker::backfill_historical_work_orders(&db, "unknown_legacy") {
                if backfilled > 0 {
                    tracing::info!("Backfilled v2.0 benchmark/quality metrics on {backfilled} historical Work Order(s)");
                }
            }
            let engine = LocalEngineManager::new(&cfg.local_engine);
            let (tx, _) = broadcast::channel::<String>(128);
            let cfg_lock = Arc::new(RwLock::new(cfg.clone()));

            scheduler::spawn_scheduler_loop(
                db.clone(),
                cfg_lock.clone(),
                engine.clone(),
                tx.clone(),
            );

            active_economy::spawn_active_economy_loop(
                db.clone(),
                cfg_lock.clone(),
                engine.clone(),
                tx.clone(),
            );

            master_relay::spawn_watchdog_loop(
                db.clone(),
                cfg_lock.clone(),
                engine.clone(),
                tx.clone(),
            );

            let install_job = Arc::new(RwLock::new(setup::InstallJobState::default()));
            warm_cache::spawn_background_prewarmer(
                db.clone(),
                cfg_lock.clone(),
                engine.clone(),
                install_job.clone(),
            );

            // Auto-provision (SHA-256 verified bundle) & auto-start Magnitude in the background
            // whenever not explicitly opted out via `disable_bundled_magnitude = true`.
            if !cfg.local_engine.disable_bundled_magnitude {
                let eng_boot = engine.clone();
                let job_boot = install_job.clone();
                let tx_boot = tx.clone();
                tokio::spawn(async move {
                    match setup::ensure_magnitude_installed_and_started(&eng_boot, &job_boot, &tx_boot).await {
                        Ok(true) => {
                            tracing::info!("Magnitude local MoE engine ready at http://127.0.0.1:10100");
                        }
                        Ok(false) => {
                            tracing::warn!("Magnitude bundle ready, but daemon did not answer :10100 yet");
                        }
                        Err(e) => {
                            tracing::warn!("Magnitude auto-provisioning skipped/failed: {e}");
                        }
                    }
                });
            }

            // Lightweight background Magnitude self-healing watchdog: revives default local
            // `:10100` Magnitude if it exits/crashes while configured as the active engine.
            {
                let cfg_wd = cfg_lock.clone();
                let eng_wd = engine.clone();
                let job_wd = install_job.clone();
                let tx_wd = tx.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(45)).await;
                    let mut consecutive_failures: u32 = 0;
                    loop {
                        let sleep_secs = 60u64
                            .saturating_mul(1u64 << consecutive_failures.min(3))
                            .min(300);
                        let cfg_snap = cfg_wd.read().await.clone();
                        let resolved_coder_ep = cfg_snap.local_engine.for_coder_role().endpoint;
                        let expected = !cfg_snap.local_engine.disable_bundled_magnitude
                            && LocalEngineManager::find_magnitude_bin().is_some()
                            && config::LocalEngineConfig::is_magnitude_endpoint(&resolved_coder_ep)
                            && LocalEngineManager::is_default_magnitude_origin(&resolved_coder_ep);
                        let job_running = job_wd.read().await.state == "running";

                        if expected && !job_running {
                            if eng_wd.is_default_magnitude_confirmed_offline().await {
                                tracing::warn!(
                                    "Magnitude watchdog: :10100 confirmed offline — attempting auto-recovery..."
                                );
                                if eng_wd.try_start_magnitude().await {
                                    consecutive_failures = 0;
                                    setup::bump_setup_revision();
                                    warm_cache::evict_prefix("topology");
                                    warm_cache::evict_prefix("models:");
                                    warm_cache::evict_local_engine_caches();
                                    let _ = tx_wd.send(
                                        serde_json::json!({
                                            "type": "setup_updated",
                                            "data": { "magnitude_online": true, "recovered": true }
                                        })
                                        .to_string(),
                                    );
                                    tracing::info!(
                                        "Magnitude watchdog: recovered http://127.0.0.1:10100"
                                    );
                                } else {
                                    consecutive_failures = consecutive_failures.saturating_add(1);
                                    tracing::warn!(
                                        "Magnitude watchdog: auto-recovery attempt failed (backoff applied)"
                                    );
                                }
                            } else if eng_wd.is_default_magnitude_ready().await {
                                consecutive_failures = 0;
                            }
                        } else if !expected {
                            consecutive_failures = 0;
                        }

                        tokio::time::sleep(std::time::Duration::from_secs(sleep_secs)).await;
                    }
                });
            }

            let state = api::AppState {
                db,
                cfg: cfg_lock,
                engine,
                tx,
                install_job,
            };
            let app = api::build_router(state);

            tracing::info!("Equinox v{} online at {url}", env!("CARGO_PKG_VERSION"));
            tracing::info!("MCP Streamable HTTP endpoint: {url}/mcp");
            tracing::info!("Config: {}", EquinoxConfig::config_path().display());

            if open {
                notify::open_in_browser(&url);
            }

            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await?;
        }
        Commands::Mcp => {
            mcp::run_stdio_bridge(cfg).await?;
        }
        Commands::Status => {
            let db = Db::open(&EquinoxConfig::db_path())?;
            let hw = config::detect_hardware();
            let engine = LocalEngineManager::new(&cfg.local_engine);
            let eng_st = engine.status(&cfg.local_engine).await;
            let provs = providers::detect_providers(&cfg).await;
            let stats = db.meridian_stats()?;

            println!("=== EQUINOX MERIDIAN STATUS ===");
            println!("Home       : {}", EquinoxConfig::home_dir().display());
            println!("Daemon RSS : {:.1} MB", hw.equinox_rss_mb);
            println!(
                "Host       : {} ({} cores) | {:.1}/{:.1} GB RAM free",
                hw.cpu_brand,
                hw.cpu_cores,
                hw.ram_available_mb as f64 / 1024.0,
                hw.ram_total_mb as f64 / 1024.0
            );
            if let Some(g) = hw.gpu {
                println!(
                    "GPU        : {} | {:.1}/{:.1} GB VRAM free ({}% util)",
                    g.name,
                    g.vram_free_mb as f64 / 1024.0,
                    g.vram_total_mb as f64 / 1024.0,
                    g.utilization_pct
                );
            }
            println!(
                "Local LLM  : {} | {} ({})",
                eng_st.status, eng_st.active_model, eng_st.active_endpoint
            );
            println!("Providers  :");
            for p in provs {
                println!(
                    "  - {:<8} : {} {}",
                    p.id,
                    if p.installed { "INSTALLED" } else { "missing" },
                    p.version.unwrap_or_default()
                );
            }
            println!(
                "Meridian   : {:.0}% local offload | {} work orders | {} memories | ~{} frontier tokens saved",
                stats.local_offload_ratio * 100.0,
                stats.total_work_orders,
                stats.memory_count,
                stats.frontier_tokens_saved
            );
        }
        Commands::Doctor => {
            let db = Db::open(&EquinoxConfig::db_path())?;
            let hw = config::detect_hardware();
            let engine = LocalEngineManager::new(&cfg.local_engine);
            let job = Arc::new(RwLock::new(setup::InstallJobState::default()));
            let st = setup::get_setup_status(&cfg, &engine, &job).await;
            let stats = db.meridian_stats()?;

            println!("=== EQUINOX v{} DOCTOR ===", env!("CARGO_PKG_VERSION"));
            println!("[OK] SQLite Shared Brain : {} ({} notas, {} rotinas ativas)", EquinoxConfig::db_path().display(), stats.memory_count, stats.active_tasks);
            println!("[OK] Hardware            : {} | {:.1} GB RAM | {}", hw.cpu_brand, hw.ram_total_mb as f64 / 1024.0, hw.gpu.as_ref().map(|g| format!("{} ({:.0} GB VRAM)", g.name, g.vram_total_mb as f64 / 1024.0)).unwrap_or_else(|| "CPU".into()));
            println!("[{}] Claude MCP         : {}", if st.claude_connected { "OK" } else { "--" }, if st.claude_connected { "conectado" } else { "não conectado" });
            println!("[{}] Codex MCP          : {}", if st.codex_connected { "OK" } else { "--" }, if st.codex_connected { "conectado" } else { "não conectado" });
            println!("[{}] Antigravity/Gemini : {}", if st.gemini_connected { "OK" } else { "--" }, if st.gemini_connected { "conectado" } else { "não conectado" });
            println!("[{}] Regras de delegação: {}", if st.protocols_synced { "OK" } else { "--" }, if st.protocols_synced { "ativas" } else { "desativadas" });
            println!(
                "[{}] Hooks PreToolUse   : {} ({})",
                if st.enforce_hooks && st.hooks_installed { "OK" } else { "--" },
                if st.enforce_hooks && st.hooks_installed { "ativos" } else { "inativos" },
                if st.hooks_providers.is_empty() { "nenhum".to_string() } else { st.hooks_providers.join(", ") }
            );
            println!("[{}] Iniciar c/ sistema : {}", if st.autostart_enabled { "OK" } else { "--" }, if st.autostart_enabled { "ativo" } else { "desativado" });
            println!("[{}] IA Local           : {} ({})", if st.local_ready { "OK" } else { "--" }, st.active_local_model, st.active_local_endpoint);
            if st.dual_lane_active || st.magnitude_installed {
                let coder_label = st
                    .coder_model
                    .as_deref()
                    .map(|m| {
                        st.magnitude_model_labels
                            .get(m)
                            .cloned()
                            .or_else(|| config::resolve_magnitude_model_label(m))
                            .unwrap_or_else(|| m.to_string())
                    })
                    .unwrap_or_else(|| st.active_local_model.clone());
                let coder_ep = st
                    .coder_endpoint
                    .as_deref()
                    .unwrap_or(&st.active_local_endpoint);
                let coder_tag = if st.coder_backend.as_deref() == Some("magnitude") {
                    if st.magnitude_online {
                        "Magnitude online"
                    } else {
                        "Magnitude offline"
                    }
                } else {
                    st.coder_backend.as_deref().unwrap_or("primary")
                };
                println!(
                    "[{}] Coder Lane         : {} ({} · {})",
                    if st.coder_ready { "OK" } else { "--" },
                    coder_label,
                    coder_ep,
                    coder_tag
                );
            }
            println!("[{}] llama-server CUDA  : {}", if st.llama_server_installed { "OK" } else { "--" }, if st.llama_server_installed { "instalado" } else { "não instalado" });
        }
        Commands::InstallShortcut => {
            let msg = setup::install_app_shortcut()?;
            println!("{msg}");
        }
        Commands::Hook { .. } | Commands::Filter { .. } => unreachable!(),
        Commands::Context { scope, provider } => {
            let db = Db::open(&EquinoxConfig::db_path())?;
            let digest = brain::build_compact_digest(&db, scope.as_deref(), &provider, 3200)?;
            println!("{}", digest.markdown);
        }
        Commands::Ombro { gpu } => {
            let db = Db::open(&EquinoxConfig::db_path())?;
            let engine = LocalEngineManager::new(&cfg.local_engine);
            let snap = ombro::build_ombro_snapshot(&db, &cfg, &engine, gpu).await;
            println!("[{}] {}", snap.mood.to_uppercase(), snap.headline_pt);
            println!("Sugestão : {}", snap.suggested_next_pt);
            println!(
                "Ativos   : {} rodando · {} atenção · {} recados · mais folgado: {}",
                snap.running_count, snap.needs_you_count, snap.unread_inbox_count, snap.coolest_provider
            );
        }
        Commands::Lease {
            repo,
            files,
            provider,
            ttl,
        } => {
            let db = Db::open(&EquinoxConfig::db_path())?;
            let (tx, _) = broadcast::channel::<String>(8);
            if files.is_empty() {
                let active = db.list_active_leases(repo.as_deref())?;
                if active.is_empty() {
                    println!("Nenhum arquivo reservado.");
                } else {
                    for l in active {
                        println!(
                            "[{}] {} -> {} ({}) expira {}",
                            l.id, l.holder_provider, l.file_pattern, l.repo_path, l.expires_at
                        );
                    }
                }
            } else {
                let repo_path = repo.unwrap_or_else(|| {
                    std::env::current_dir()
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_else(|_| ".".into())
                });
                // Prefer live HTTP daemon first so Dashboard SSE & warm caches update instantaneously!
                let http_url = format!("{}/api/orchestrator/leases", cfg.base_url());
                let http_ok = reqwest::Client::builder()
                    .timeout(std::time::Duration::from_millis(2000))
                    .build()
                    .ok()
                    .map(|c| {
                        c.post(&http_url).json(&serde_json::json!({
                            "repo_path": repo_path,
                            "files": files,
                            "holder_provider": provider,
                            "reason": "CLI lease",
                            "ttl_mins": ttl,
                        }))
                    });
                let live_res = if let Some(req) = http_ok {
                    match req.send().await {
                        Ok(r) if r.status().is_success() => r.json::<orchestrator::LeaseAcquireResult>().await.ok(),
                        _ => None,
                    }
                } else {
                    None
                };
                let res = match live_res {
                    Some(r) => r,
                    None => orchestrator::acquire_file_leases(
                        &db,
                        &tx,
                        orchestrator::AcquireLeaseReq {
                            repo_path,
                            files,
                            literal_files: vec![],
                            holder_provider: provider,
                            holder_session: None,
                            reason: Some("CLI lease".into()),
                            ttl_mins: Some(ttl),
                        },
                    )?,
                };
                println!(
                    "Reservados: {} | Conflitos: {}",
                    res.acquired.len(),
                    res.conflicts.len()
                );
                for c in res.conflicts {
                    println!(
                        "  CONFLITO: {} já está reservado por {} ({})",
                        c.requested_file, c.held_by_provider, c.reason
                    );
                }
            }
        }
        Commands::Inbox {
            provider,
            to,
            subject,
            body,
            project,
        } => {
            let db = Db::open(&EquinoxConfig::db_path())?;
            let (tx, _) = broadcast::channel::<String>(8);
            if let (Some(target), Some(subj), Some(text)) = (to, subject, body) {
                // Prefer live HTTP daemon first so Dashboard SSE & urgent inbox update instantaneously!
                let http_url = format!("{}/api/orchestrator/messages", cfg.base_url());
                let live_msg = if let Ok(c) = reqwest::Client::builder()
                    .timeout(std::time::Duration::from_millis(2000))
                    .build()
                {
                    match c
                        .post(&http_url)
                        .json(&serde_json::json!({
                            "from_provider": provider,
                            "to_provider": target,
                            "project": project,
                            "subject": subj,
                            "body": text,
                        }))
                        .send()
                        .await
                    {
                        Ok(r) if r.status().is_success() => r.json::<db::AgentMessage>().await.ok(),
                        _ => None,
                    }
                } else {
                    None
                };
                let msg = match live_msg {
                    Some(m) => m,
                    None => orchestrator::send_agent_message(
                        &db,
                        &tx,
                        orchestrator::SendAgentMsgReq {
                            from_provider: provider,
                            to_provider: target,
                            project: Some(project),
                            subject: subj,
                            body: text,
                            thread_id: None,
                            kind: None,
                            session_outcome: None,
                            session_claim_token: None,
                        },
                    )?,
                };
                println!("Enviado [{}] {} -> {}: {}", msg.id, msg.from_provider, msg.to_provider, msg.subject);
            } else {
                let target = if provider == "all" { None } else { Some(provider.as_str()) };
                let msgs = db.list_agent_messages(target, false, 15)?;
                if msgs.is_empty() {
                    println!("Inbox vazia.");
                } else {
                    for m in msgs {
                        println!(
                            "[{}] ({}) {} -> {}: {} — {}",
                            m.status, m.project, m.from_provider, m.to_provider, m.subject, m.body
                        );
                    }
                }
            }
        }
        Commands::Offload {
            title,
            spec,
            repo,
            engine,
            verify,
            by,
            wait,
        } => {
            let url = format!("{}/api/work-orders", cfg.base_url());
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(15))
                .build()?;
            let resp = client
                .post(&url)
                .json(&serde_json::json!({
                    "title": title,
                    "spec": spec,
                    "repo_path": repo,
                    "target_engine": engine,
                    "verify_cmd": verify,
                    "requested_by": by,
                }))
                .send()
                .await?;
            let text = resp.text().await?;
            if !wait {
                println!("{text}");
            } else {
                let created: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
                let wo_id = created.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                if wo_id.is_empty() {
                    println!("{text}");
                } else {
                    let poll_url = format!("{}/api/work-orders/{wo_id}", cfg.base_url());
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(150);
                    let mut final_body = text;
                    while std::time::Instant::now() < deadline {
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        if let Ok(r) = client.get(&poll_url).send().await {
                            if let Ok(t) = r.text().await {
                                final_body = t.clone();
                                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
                                    let st = v.get("status").and_then(|s| s.as_str()).unwrap_or("");
                                    if matches!(st, "succeeded" | "applied" | "failed" | "cancelled") {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    println!("{final_body}");
                }
            }
        }
        Commands::Spawn {
            to,
            repo,
            title,
            prompt,
            model,
            by,
            keep_listening,
        } => {
            let url = format!("{}/api/orchestrator/sessions/spawn", cfg.base_url());
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(15))
                .build()?;
            let resp = client
                .post(&url)
                .json(&serde_json::json!({
                    "target_provider": to,
                    "requested_by": by,
                    "model": model,
                    "repo_path": repo,
                    "title": title,
                    "prompt": prompt,
                    "keep_listening": keep_listening,
                }))
                .send()
                .await?;
            println!("{}", resp.text().await?);
        }
        Commands::Handoff {
            project,
            repo,
            from,
            to,
            summary,
            next,
        } => {
            let db = Db::open(&EquinoxConfig::db_path())?;
            let (tx, _) = broadcast::channel::<String>(8);
            let saved = telemetry::capture_session_handoff(
                &db,
                &tx,
                telemetry::CaptureHandoffReq {
                    live_session_id: None,
                    source_provider: Some(from),
                    source_session_id: None,
                    target_provider: Some(to),
                    project: Some(project),
                    repo_path: Some(repo),
                    title: None,
                    objective: Some(summary.clone()),
                    completed_summary: Some(summary),
                    pending_next_steps: Some(next),
                    touched_files: vec![],
                    auto_wip_commit: false,
                },
            )?;
            println!("Handoff salvo: {} (branch: {:?})", saved.id, saved.git_branch);
        }
        Commands::Map { repo } => {
            let summary = codemap::build_code_map(&repo)?;
            println!(
                "CodeMap gerado em {} ({} arquivos · {} símbolos · {} rotas · {}ms)",
                summary.map_path,
                summary.files_scanned,
                summary.symbols_indexed,
                summary.routes_found,
                summary.duration_ms
            );
        }
        Commands::Symbol { query, repo, limit } => {
            let hits = codemap::find_symbols(&repo, &query, limit)?;
            if hits.is_empty() {
                println!("Nenhum símbolo encontrado para `{query}`.");
            } else {
                for h in hits {
                    println!("{}:{} [{}] {}", h.file, h.line, h.kind, h.signature);
                }
            }
        }
        Commands::Wiki { repo, gpu } => {
            let db = Db::open(&EquinoxConfig::db_path())?;
            let engine = LocalEngineManager::new(&cfg.local_engine);
            let (tx, _) = broadcast::channel::<String>(8);
            let res = wiki::compile_project_wiki(&db, &cfg, &engine, &tx, &repo, gpu).await?;
            println!("{} ({} páginas em {})", res.message, res.pages_written.len(), res.wiki_dir);
        }
        Commands::Review {
            repo,
            engine: rev_engine,
            council,
            author,
            local_only,
        } => {
            let db = Db::open(&EquinoxConfig::db_path())?;
            let local_eng = LocalEngineManager::new(&cfg.local_engine);
            let (tx, _) = broadcast::channel::<String>(8);
            let canonical_repo = review::canonicalize_repo_path(&repo);
            if council {
                let res = review::generate_adversarial_council_review(
                    &db,
                    &cfg,
                    &local_eng,
                    &tx,
                    review::CouncilReviewReq {
                        repo_path: canonical_repo,
                        project: None,
                        author_provider: author,
                        work_order_id: None,
                        reviewers: vec![],
                        notify_author: true,
                        local_only,
                    },
                )
                .await?;
                println!(
                    "[COUNCIL: {} · {}% cob.] {}",
                    res.consensus.to_uppercase(),
                    res.coverage_pct,
                    res.card.headline_pt
                );
                for v in &res.votes {
                    println!("  - {} ({}, {}ms): {}", v.reviewer, v.verdict, v.duration_ms, v.headline_pt);
                }
                for r in &res.card.risks_pt {
                    println!("  ! RISCO: {r}");
                }
                if res.notified_author {
                    println!("  → Autor notificado na Equinox Inbox.");
                }
            } else {
                if local_only && !rev_engine.eq_ignore_ascii_case("local") {
                    anyhow::bail!(
                        "Conflito de privacidade: `--local-only` não permite `--engine {rev_engine}`. Use `--engine local` ou remova `--engine`."
                    );
                }
                let effective_engine = if local_only { "local".to_string() } else { rev_engine };
                let card = review::generate_review_card(
                    &db,
                    &cfg,
                    &local_eng,
                    &tx,
                    review::GenerateReviewReq {
                        repo_path: canonical_repo,
                        project: None,
                        work_order_id: None,
                        reviewer_engine: Some(effective_engine),
                        local_only,
                    },
                )
                .await?;
                println!("[{}] {}", card.verdict.to_uppercase(), card.headline_pt);
                for c in &card.changes_pt {
                    println!("  • {c}");
                }
                for r in &card.risks_pt {
                    println!("  ! RISCO: {r}");
                }
            }
        }
        Commands::Guard { target, repo, staged } => {
            if target.eq_ignore_ascii_case("install") {
                let msg = review::install_guard_hook(&repo)?;
                println!("{msg}");
            } else if target.eq_ignore_ascii_case("uninstall") {
                let msg = review::uninstall_guard_hook(&repo)?;
                println!("{msg}");
            } else if target.eq_ignore_ascii_case("status") {
                let st = review::guard_hook_status(&repo)?;
                println!(
                    "[EQUINOX GUARD STATUS] installed={} reachable={} binary_exists={} hook={}",
                    st.installed, st.reachable, st.binary_exists, st.hook_path
                );
            } else {
                let rep = review::run_guard_scan(&target, staged)?;
                let cov_badge = if rep.coverage_complete {
                    "COBERTURA COMPLETA"
                } else {
                    "COBERTURA PARCIAL"
                };
                if rep.passed {
                    println!(
                        "[EQUINOX GUARD PASS · {cov_badge}] {} arquivo(s) escaneado(s) ({}) — 0 bloqueadores.",
                        rep.files_scanned,
                        if rep.staged_only { "staged" } else { "working tree" }
                    );
                    for w in &rep.warnings {
                        println!("  (cobertura) {w}");
                    }
                    for r in &rep.risks {
                        println!("  (aviso) {r}");
                    }
                } else {
                    eprintln!(
                        "[EQUINOX GUARD BLOCKED · {cov_badge}] {} risco(s) crítico(s) em {} arquivo(s):",
                        rep.risks.len(),
                        rep.files_scanned
                    );
                    for w in &rep.warnings {
                        eprintln!("  (cobertura) {w}");
                    }
                    for r in &rep.risks {
                        eprintln!("  ! {r}");
                    }
                    std::process::exit(2);
                }
            }
        }
        Commands::Onboard {
            apply,
            mcp_only,
            local_engine,
        } => {
            let db = Db::open(&EquinoxConfig::db_path())?;
            let (tx, _) = broadcast::channel::<String>(8);
            let report = setup::run_onboard_cli(
                &db,
                &mut cfg,
                &tx,
                apply,
                local_engine.map(OnboardLocalEngine::as_str),
                mcp_only,
            )
            .await?;
            println!("{report}");
        }
        Commands::Uninstall { restore } => {
            let report = setup::run_uninstall_restore_cli(restore)?;
            println!("{report}");
        }
        Commands::Cost { days } => {
            let db = Db::open(&EquinoxConfig::db_path())?;
            let rep = economics::compute_economics_report(&db, &cfg, days);
            let mult = if rep.currency == "BRL" { rep.usd_to_brl } else { 1.0 };
            let sym = if rep.currency == "BRL" { "R$" } else { "US$" };
            println!(
                "=== EQUINOX ECONOMICS ({}d · {}) ===",
                rep.window_days, rep.currency
            );
            println!(
                "Valor API equivalente : {sym} {:.2}  (projeção 30d: {sym} {:.2})",
                rep.api_equivalent_usd * mult,
                rep.projected_30d_api_usd * mult
            );
            println!(
                "Assinaturas ({}d)      : {sym} {:.2}  ({sym} {:.2}/mês) · ROI: {:.1}x",
                rep.window_days,
                rep.window_subscriptions_usd * mult,
                rep.monthly_subscriptions_usd * mult,
                rep.roi_multiplier
            );
            println!(
                "Economizado           : {sym} {:.2} direto Equinox ({sym} {:.2} GPU local - {sym} {:.2} luz + {sym} {:.2} RTK/ctx) | Cache: {sym} {:.2}",
                rep.savings.direct_equinox_saved_usd * mult,
                rep.savings.local_gpu_savings_usd * mult,
                rep.savings.local_gpu_power_usd * mult,
                rep.savings.cli_and_context_savings_usd * mult,
                rep.savings.cache_savings_usd * mult
            );
            println!(
                "Custo médio / tarefa  : {sym} {:.2} ({} tarefas)",
                rep.cost_per_task_usd * mult,
                rep.total_tasks
            );
            println!("\n--- Assinaturas (ROI) ---");
            for p in &rep.providers {
                println!(
                    "  {:11} | plano {sym} {:6.0}/mês | API 30d {sym} {:7.2} | {:4.1}x | {}",
                    p.label,
                    p.monthly_plan_usd * mult,
                    p.projected_30d_api_usd * mult,
                    p.roi_multiplier,
                    p.advice_pt
                );
            }
            if !rep.projects.is_empty() {
                println!("\n--- Top Projetos ---");
                for pr in rep.projects.iter().take(8) {
                    println!(
                        "  {:20} | {sym} {:7.2} ({:4.1}%) | {} tarefas ({sym} {:.2}/tarefa) | {}",
                        pr.project,
                        pr.api_equivalent_usd * mult,
                        pr.share_pct,
                        pr.tasks_count,
                        pr.cost_per_task_usd * mult,
                        pr.top_provider
                    );
                }
            }
            if !rep.opportunities.is_empty() {
                println!("\n--- Dinheiro na Mesa ---");
                for opp in &rep.opportunities {
                    println!(
                        "  • {} (~{sym} {:.2}/mês): {}",
                        opp.title_pt,
                        opp.est_monthly_usd * mult,
                        opp.detail_pt
                    );
                }
            }
        }
        Commands::ImportTasks => {
            let db = Db::open(&EquinoxConfig::db_path())?;
            let summary = scheduler::import_external_tasks(&db)?;
            println!(
                "Imported {} new task(s) from Claude/Codex ({} existing preserved, paused by default):",
                summary.imported, summary.synced
            );
            for t in summary.tasks {
                println!(
                    "  - [{}] {} ({} | schedule: {})",
                    t.tier, t.name, t.source, t.schedule
                );
            }
        }
        Commands::BootstrapQwen4 => {
            let hw = config::detect_hardware();
            let plan = bootstrap::build_qwen4_bootstrap(&cfg, &hw);
            let mcp = bootstrap::build_mcp_snippets(&cfg);
            println!("=== EQUINOX QWEN4-35B-A3B BOOTSTRAP ===");
            println!("Hardware    : {}", plan.hardware_summary);
            println!("Recommended : {}", plan.recommended_quant);
            println!("\nIMPORTANT PLE/ENGRAM NOTE:\n{}\n", plan.ple_warning);
            println!("1) Download GGUF + Separate PLE table:");
            for cmd in plan.download_commands {
                println!("   {cmd}");
            }
            println!("\n2) Launch llama-server directly:");
            println!("   {}\n", plan.llama_server_command);
            println!("3) Or paste into {} for on-demand VRAM load/unload:", EquinoxConfig::config_path().display());
            println!("{}", plan.equinox_config_snippet);
            println!("=== MCP CONNECTION SNIPPETS ===");
            println!("Claude Code (HTTP) : {}", mcp.claude_cli_http);
            println!("Claude Code (stdio): {}", mcp.claude_cli_stdio);
            println!("\nCodex CLI (~/.codex/config.toml):\n{}", mcp.codex_toml);
            println!("Gemini / Antigravity (mcp_config.json):\n{}", mcp.gemini_json);
        }
        Commands::License { action } => match action.unwrap_or(LicenseAction::Status { json: false }) {
            LicenseAction::Status { json } => {
                let st = license::current_status();
                if json {
                    println!("{}", serde_json::to_string_pretty(&st)?);
                } else {
                    println!("=== EQUINOX LICENSE STATUS (100% OFFLINE) ===");
                    println!("Standing   : {:?}", st.standing);
                    println!("Summary    : {}", st.message);
                    println!("Key File   : {}", st.key_path.display());
                    println!("Key SHA256 : {}", st.pubkey_sha256_prefix);
                    if let Some(p) = &st.payload {
                        println!("License ID : {}", p.id);
                        println!("Holder     : {}", p.email);
                        println!("Tier/Seats : {} ({} seat(s))", p.tier, p.seats);
                        println!("Mode       : {}", p.mode);
                    }
                }
                if st.standing == license::LicenseStanding::InvalidKey {
                    std::process::exit(2);
                }
            }
            LicenseAction::Activate { stdin, file } => {
                let raw = license::read_key_input(file.as_deref(), stdin)?;
                let st = license::activate_license_key(&raw)?;
                println!("✓ Offline Ed25519 signature verified and saved privately.");
                println!("  {}", st.message);
            }
            LicenseAction::Clear => {
                if license::clear_license_key()? {
                    println!("✓ Removed commercial license key. Running in Community / MIT mode.");
                } else {
                    println!("No license key file found ({}).", license::license_path().display());
                }
            }
        },
    }
    Ok(())
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    #[test]
    fn onboard_local_engine_validates_strict_enum_via_clap() {
        let ok_mag = Cli::try_parse_from(["equinox", "onboard", "--local-engine", "magnitude"]).unwrap();
        match ok_mag.command {
            Some(Commands::Onboard {
                apply: false,
                mcp_only: false,
                local_engine: Some(OnboardLocalEngine::Magnitude),
            }) => {}
            _ => panic!("unexpected parse for onboard magnitude"),
        }
        let ok_mcp_only =
            Cli::try_parse_from(["equinox", "onboard", "--apply", "--mcp-only"]).unwrap();
        match ok_mcp_only.command {
            Some(Commands::Onboard {
                apply: true,
                mcp_only: true,
                local_engine: None,
            }) => {}
            _ => panic!("unexpected parse for onboard --apply --mcp-only"),
        }
        let dry_mcp_only = setup::run_onboard_dry_run_cli(None, true).unwrap();
        assert!(dry_mcp_only.contains("--mcp-only"));
        assert!(dry_mcp_only.contains("ZERO hooks"));
        assert!(!dry_mcp_only.contains("install PreToolUse"));
        assert!(
            Cli::try_parse_from(["equinox", "onboard", "--local-engine", "bogus_engine"]).is_err(),
            "M-12: Invalid `--local-engine` preset MUST fail CLI validation before applying changes!"
        );
    }
}
