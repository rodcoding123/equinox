use crate::config::LocalEngineConfig;
use anyhow::{Context, Result, anyhow};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, RwLock};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredBackend {
    pub name: String,
    pub endpoint: String,
    pub online: bool,
    pub models: Vec<String>,
    pub latency_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineRuntimeStatus {
    pub status: String, // "ready" | "loading" | "idle_unloaded" | "offline"
    pub mode: String,
    pub active_endpoint: String,
    pub active_model: String,
    pub managed_pid: Option<u32>,
    pub idle_seconds: Option<u64>,
    pub idle_unload_secs: u64,
    pub ple_configured: bool,
    pub discovered_backends: Vec<DiscoveredBackend>,
    pub last_error: Option<String>,
}

struct ManagedProcess {
    child: Child,
    pid: Option<u32>,
}

struct InnerState {
    managed: Option<ManagedProcess>,
    last_used: Option<Instant>,
    status: String,
    active_endpoint: String,
    active_model: String,
    last_error: Option<String>,
}

#[derive(Clone)]
pub struct LocalEngineManager {
    client: Client,
    /// Dedicated strictly-local HTTP transport: zero redirects (`Policy::none()`) & zero proxy env vars (`.no_proxy()`).
    loopback_client: Client,
    inner: Arc<RwLock<InnerState>>,
    start_lock: Arc<Mutex<()>>,
    in_flight: Arc<AtomicUsize>,
}

struct InFlightGuard(Arc<AtomicUsize>);
impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl LocalEngineManager {
    pub fn new(cfg: &LocalEngineConfig) -> Self {
        let client = Client::builder()
            .timeout(Duration::from_secs(48))
            .build()
            .expect("reqwest client");
        let loopback_client = Client::builder()
            .timeout(Duration::from_secs(48))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .expect("reqwest loopback client");
        Self {
            client,
            loopback_client,
            inner: Arc::new(RwLock::new(InnerState {
                managed: None,
                last_used: None,
                status: "idle_unloaded".to_string(),
                active_endpoint: cfg.endpoint.clone(),
                active_model: cfg.model.clone(),
                last_error: None,
            })),
            start_lock: Arc::new(Mutex::new(())),
            in_flight: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Returns true ONLY when `endpoint` strictly targets a loopback host (`127.x.x.x`, `::1`, or `localhost`).
    /// Rejects non-loopback IPs, remote hostnames, userinfo smuggling (`127.0.0.1@evil.com`), and subdomain tricks (`127.0.0.1.evil.com`).
    pub fn is_loopback_endpoint(endpoint: &str) -> bool {
        let trimmed = endpoint.trim();
        let rest = match trimmed
            .strip_prefix("http://")
            .or_else(|| trimmed.strip_prefix("https://"))
        {
            Some(r) => r,
            None => return false,
        };
        let authority = rest.split('/').next().unwrap_or("");
        if authority.is_empty() || authority.contains('@') {
            return false;
        }
        let host = if let Some(after_bracket) = authority.strip_prefix('[') {
            match after_bracket.split_once(']') {
                Some((ipv6, tail)) if tail.is_empty() || tail.starts_with(':') => ipv6,
                _ => return false,
            }
        } else {
            authority.split(':').next().unwrap_or("")
        };
        if host.eq_ignore_ascii_case("localhost") {
            return true;
        }
        if let Ok(ip) = host.parse::<std::net::IpAddr>() {
            return ip.is_loopback();
        }
        false
    }

    pub async fn probe_backends(&self, cfg: &LocalEngineConfig) -> Vec<DiscoveredBackend> {
        self.probe_backends_filtered(cfg, false).await
    }

    async fn probe_backends_filtered(
        &self,
        cfg: &LocalEngineConfig,
        loopback_only: bool,
    ) -> Vec<DiscoveredBackend> {
        let mut candidates = Vec::new();
        let configured = crate::config::EquinoxConfig::normalize_local_endpoint(&cfg.endpoint, &cfg.mode);
        if !loopback_only || Self::is_loopback_endpoint(&configured) {
            candidates.push(("configured".to_string(), configured));
        }
        // P1 Dual-Lane: also probe dedicated `coder_endpoint` if configured and distinct!
        if let Some(ref cep) = cfg.coder_endpoint {
            let norm_cep = crate::config::EquinoxConfig::normalize_local_endpoint(cep, "external");
            if !norm_cep.is_empty() && (!loopback_only || Self::is_loopback_endpoint(&norm_cep)) {
                candidates.push(("coder-lane".to_string(), norm_cep));
            }
        }
        candidates.push(("magnitude".to_string(), "http://127.0.0.1:10100/inference/v1".to_string()));
        candidates.push(("llama-server".to_string(), "http://127.0.0.1:8080/v1".to_string()));
        candidates.push(("lm-studio".to_string(), "http://127.0.0.1:1234/v1".to_string()));
        candidates.push(("ollama".to_string(), "http://127.0.0.1:11434/v1".to_string()));
        // Deduplicate by endpoint keeping first label
        let mut seen = std::collections::HashSet::new();
        candidates.retain(|(_, ep)| seen.insert(ep.clone()));

        let mut probe_builder = Client::builder().timeout(Duration::from_millis(900));
        if loopback_only {
            probe_builder = probe_builder
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy();
        }
        let probe_client = probe_builder
            .build()
            .unwrap_or_else(|_| if loopback_only { self.loopback_client.clone() } else { self.client.clone() });

        let mut handles = Vec::new();
        for (name, ep) in candidates {
            let c = probe_client.clone();
            handles.push(tokio::spawn(async move {
                let t0 = Instant::now();
                let url = format!("{}/models", ep.trim_end_matches('/'));
                match c.get(&url).send().await {
                    Ok(resp) if resp.status().is_success() => {
                        // P0 Strict `/models` JSON schema validation: reject HTML, non-JSON,
                        // oversized payloads (> 2 MiB), or objects lacking a valid OpenAI `data` array
                        // so unrelated services on :10100/:8080/:1234 can NEVER spoof an online engine!
                        let valid_models = match resp.bytes().await {
                            Ok(bytes) if bytes.len() <= 2 * 1024 * 1024 => {
                                parse_openai_models_response(&bytes)
                            }
                            _ => None,
                        };
                        if let Some(models) = valid_models {
                            DiscoveredBackend {
                                name,
                                endpoint: ep,
                                online: true,
                                models,
                                latency_ms: t0.elapsed().as_millis() as u64,
                            }
                        } else {
                            DiscoveredBackend {
                                name,
                                endpoint: ep,
                                online: false,
                                models: vec![],
                                latency_ms: t0.elapsed().as_millis() as u64,
                            }
                        }
                    }
                    _ => DiscoveredBackend {
                        name,
                        endpoint: ep,
                        online: false,
                        models: vec![],
                        latency_ms: t0.elapsed().as_millis() as u64,
                    },
                }
            }));
        }

        let mut out = Vec::new();
        for h in handles {
            if let Ok(b) = h.await {
                out.push(b);
            }
        }
        out
    }

    pub async fn status(&self, cfg: &LocalEngineConfig) -> EngineRuntimeStatus {
        let backends = self.probe_backends(cfg).await;
        let mut st = self.inner.write().await;

        // Clean up exited managed process if any
        if let Some(m) = st.managed.as_mut() {
            if let Ok(Some(_)) = m.child.try_wait() {
                st.managed = None;
                st.status = "idle_unloaded".to_string();
            }
        }

        let configured_ep = cfg.endpoint.trim_end_matches('/');
        let any_online = backends
            .iter()
            .find(|b| b.online && b.endpoint.trim_end_matches('/') == configured_ep)
            .or_else(|| {
                if cfg.mode == "managed_llama_server" {
                    None
                } else {
                    backends.iter().find(|b| b.online)
                }
            });
        if let Some(online) = any_online {
            st.status = "ready".to_string();
            st.active_endpoint = online.endpoint.clone();
            st.active_model = pick_preferred_model(&online.models, &cfg.model);
        } else if st.managed.is_none() && st.status != "loading" {
            st.status = if cfg.model_path.is_some() {
                "idle_unloaded".to_string()
            } else {
                "offline".to_string()
            };
        }

        EngineRuntimeStatus {
            status: st.status.clone(),
            mode: cfg.mode.clone(),
            active_endpoint: st.active_endpoint.clone(),
            active_model: st.active_model.clone(),
            managed_pid: st.managed.as_ref().and_then(|m| m.pid),
            idle_seconds: st.last_used.map(|t| t.elapsed().as_secs()),
            idle_unload_secs: cfg.idle_unload_secs,
            ple_configured: cfg
                .ple_path
                .as_ref()
                .map(|p| !p.trim().is_empty())
                .unwrap_or(false),
            discovered_backends: backends,
            last_error: st.last_error.clone(),
        }
    }

    pub async fn start_managed(&self, cfg: &LocalEngineConfig) -> Result<EngineRuntimeStatus> {
        // Serialize concurrent cold starts so parallel Work Orders wait for the first load
        // instead of double-spawning llama-server or failing with "loading" status.
        let _start_guard = self.start_lock.lock().await;

        let model_path = cfg
            .model_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                anyhow!(
                    "model_path is not configured. Set local_engine.model_path in ~/.equinox/config.toml or use the Qwen4 Bootstrap wizard."
                )
            })?;
        let local_default_bin = crate::config::EquinoxConfig::home_dir()
            .join("bin")
            .join(if cfg!(windows) { "llama-server.exe" } else { "llama-server" });
        let bin_owned = cfg
            .llama_server_bin
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(String::from)
            .unwrap_or_else(|| {
                if local_default_bin.is_file() {
                    local_default_bin.to_string_lossy().to_string()
                } else {
                    "llama-server".to_string()
                }
            });
        let bin = if bin_owned == "llama-server" && local_default_bin.is_file() {
            local_default_bin.to_string_lossy().to_string()
        } else {
            bin_owned
        };

        // Never hijack Ollama's reserved port 11434 when spawning managed llama-server
        let raw_port = parse_port_from_url(&cfg.endpoint).unwrap_or(8080);
        let port = if raw_port == 11434 { 8080 } else { raw_port };

        {
            let mut st = self.inner.write().await;
            if let Some(m) = st.managed.as_mut() {
                if let Ok(Some(_)) = m.child.try_wait() {
                    st.managed = None;
                } else {
                    drop(st);
                    return Ok(self.status(cfg).await);
                }
            }
            st.status = "loading".to_string();
            st.last_error = None;
        }

        let mut cmd = Command::new(&bin);
        cmd.arg("-m")
            .arg(model_path)
            .arg("--host")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string())
            .arg("-ctk")
            .arg(&cfg.kv_cache_type)
            .arg("-ctv")
            .arg(&cfg.kv_cache_type)
            .arg("--jinja")
            .arg("--no-reasoning-preserve");

        // When gpu_layers < 0 (smart auto-fit), let llama-server --fit on automatically
        // pack maximum MoE layers into available VRAM without OOM on 8/12/16/24GB GPUs.
        if cfg.gpu_layers < 0 {
            // Keep 2048 MiB VRAM headroom on primary display GPUs so Windows WDDM never
            // spills CUDA buffers over PCIe into system RAM (which tanks speed from ~45 t/s to ~2 t/s),
            // and omit `-np` so llama-server keeps `kv_unified = true`.
            cmd.arg("-fit")
                .arg("on")
                .arg("-fitt")
                .arg("2048")
                .arg("-fitc")
                .arg(cfg.ctx_size.to_string());
        } else {
            cmd.arg("-c")
                .arg(cfg.ctx_size.to_string())
                .arg("-ngl")
                .arg(cfg.gpu_layers.to_string());
        }

        if let Some(ple) = cfg.ple_path.as_deref().filter(|s| !s.trim().is_empty()) {
            cmd.arg("--ple").arg(ple);
            if !cfg.lazy_mode.trim().is_empty() {
                cmd.arg("--lazy-mode").arg(&cfg.lazy_mode);
            }
        }
        if cfg.spec_mtp {
            cmd.arg("--spec-type").arg("draft-mtp");
        }
        for arg in &cfg.extra_args {
            cmd.arg(arg);
        }

        let log_path = crate::config::EquinoxConfig::home_dir().join("llama-server.log");
        let stderr_cfg = std::fs::File::create(&log_path)
            .map(Stdio::from)
            .unwrap_or_else(|_| Stdio::null());
        cmd.stdout(Stdio::null()).stderr(stderr_cfg).kill_on_drop(true);

        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let mut st = self.inner.write().await;
                st.status = "offline".to_string();
                st.last_error = Some(format!("Failed to spawn {bin}: {e}"));
                return Err(anyhow!("Failed to spawn {bin}: {e}"));
            }
        };
        let pid = child.id();
        let endpoint = format!("http://127.0.0.1:{port}/v1");

        {
            let mut st = self.inner.write().await;
            st.managed = Some(ManagedProcess { child, pid });
            st.active_endpoint = endpoint.clone();
            st.active_model = cfg.model.clone();
            st.last_used = Some(Instant::now());
        }

        // Wait up to 120s for llama-server /v1/models readiness (large 18GB+ MoE load) — strictly loopback, no redirects, no proxy
        let models_url = format!("{endpoint}/models");
        let probe = Client::builder()
            .timeout(Duration::from_secs(2))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()?;
        for _ in 0..120 {
            {
                let mut st = self.inner.write().await;
                if let Some(m) = st.managed.as_mut() {
                    if let Ok(Some(exit)) = m.child.try_wait() {
                        st.managed = None;
                        st.status = "offline".to_string();
                        st.last_error = Some(format!("llama-server exited early ({exit}). Check ~/.equinox/llama-server.log"));
                        break;
                    }
                }
            }
            if let Ok(resp) = probe.get(&models_url).send().await {
                if resp.status().is_success() {
                    let mut st = self.inner.write().await;
                    st.status = "ready".to_string();
                    st.last_used = Some(Instant::now());
                    break;
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        Ok(self.status(cfg).await)
    }

    pub async fn unload_managed(&self) -> Result<bool> {
        let mut st = self.inner.write().await;
        if let Some(mut m) = st.managed.take() {
            let _ = m.child.kill().await;
            st.status = "idle_unloaded".to_string();
            st.last_used = None;
            return Ok(true);
        }
        Ok(false)
    }

    pub async fn maybe_unload_if_idle(&self, idle_unload_secs: u64) -> bool {
        if idle_unload_secs == 0 || self.in_flight.load(Ordering::SeqCst) > 0 {
            return false;
        }
        let should_unload = {
            let st = self.inner.read().await;
            st.managed.is_some()
                && st
                    .last_used
                    .map(|t| t.elapsed().as_secs() >= idle_unload_secs)
                    .unwrap_or(false)
        };
        if should_unload {
            return self.unload_managed().await.unwrap_or(false);
        }
        false
    }

    /// Attempts to start Ollama silently in the background when configured on :11434 and offline
    /// (for example right after an Ollama auto-update closes the tray daemon).
    /// Strictly uses a no-redirect, no-proxy loopback client.
    async fn try_start_ollama(&self) -> bool {
        let _start_guard = self.start_lock.lock().await;
        let probe = Client::builder()
            .timeout(Duration::from_millis(900))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap_or_else(|_| self.loopback_client.clone());
        if probe
            .get("http://127.0.0.1:11434/api/tags")
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
        {
            return true;
        }

        let mut candidates: Vec<String> = vec!["ollama".to_string()];
        #[cfg(windows)]
        if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
            let p = std::path::PathBuf::from(local_app)
                .join("Programs")
                .join("Ollama")
                .join("ollama.exe");
            if p.is_file() {
                candidates.insert(0, p.to_string_lossy().to_string());
            }
        }

        let mut spawned = false;
        for bin in candidates {
            let mut cmd = std::process::Command::new(&bin);
            cmd.arg("serve")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x08000000 | 0x00000008); // CREATE_NO_WINDOW | DETACHED_PROCESS
            }
            if cmd.spawn().is_ok() {
                spawned = true;
                break;
            }
        }
        if !spawned {
            return false;
        }

        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if probe
                .get("http://127.0.0.1:11434/api/tags")
                .send()
                .await
                .map(|r| r.status().is_success())
                .unwrap_or(false)
            {
                return true;
            }
        }
        false
    }

    /// Resolves an active (endpoint, model) — auto-starting Ollama on :11434 or managed llama-server on demand.
    #[allow(dead_code)]
    pub async fn ensure_ready(&self, cfg: &LocalEngineConfig) -> Result<(String, String)> {
        self.ensure_ready_scoped(cfg, false).await
    }

    /// P1 WDDM Mutual VRAM Exclusion: before dispatching to Magnitude (`:10100/inference/v1`) on
    /// GPUs with <= 16 GB VRAM (or unknown VRAM), stop Equinox's managed `llama-server` AND evict
    /// resident Ollama models via `POST /api/generate { model, keep_alive: 0 }` so Windows WDDM
    /// never triggers PCIe thrashing (`45 t/s -> 2 t/s`)!
    async fn evict_ollama_models_at(&self, ollama_base: &str) -> usize {
        let base = ollama_base.trim_end_matches('/');
        let client = Client::builder()
            .timeout(Duration::from_millis(1200))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap_or_else(|_| self.loopback_client.clone());
        let Ok(resp) = client.get(format!("{base}/api/ps")).send().await else {
            return 0;
        };
        if !resp.status().is_success() {
            return 0;
        }
        let Ok(body) = resp.json::<Value>().await else {
            return 0;
        };
        let loaded: Vec<String> = body
            .get("models")
            .and_then(|m| m.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| {
                        item.get("name")
                            .or_else(|| item.get("model"))
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut evicted = 0usize;
        for model_name in loaded {
            let res = client
                .post(format!("{base}/api/generate"))
                .json(&json!({ "model": model_name, "keep_alive": 0 }))
                .send()
                .await;
            if res.map(|r| r.status().is_success()).unwrap_or(false) {
                evicted += 1;
            }
        }
        evicted
    }

    async fn enforce_wddm_vram_exclusion_for_magnitude(&self) {
        let vram_mb = crate::config::detect_hardware()
            .gpu
            .map(|g| g.vram_total_mb);
        // Apply mutual exclusion on <= 16 GB GPUs (16,384 MiB + small driver rounding) or unknown VRAM.
        if vram_mb.map(|v| v > 17_408).unwrap_or(false) {
            return;
        }
        let stopped_llama = self.unload_managed().await.unwrap_or(false);
        let evicted_ollama = self.evict_ollama_models_at("http://127.0.0.1:11434").await;
        if stopped_llama || evicted_ollama > 0 {
            tracing::info!(
                stopped_llama,
                evicted_ollama,
                vram_mb = ?vram_mb,
                "WDDM Mutual VRAM Exclusion: freed resident local GPU weights before dispatching to Magnitude"
            );
        }
    }

    async fn ensure_ready_scoped(
        &self,
        cfg: &LocalEngineConfig,
        require_loopback: bool,
    ) -> Result<(String, String)> {
        if require_loopback && !Self::is_loopback_endpoint(&cfg.endpoint) {
            return Err(anyhow!(
                "Modo --local-only bloqueou inferência: endpoint configurado (`{}`) não é loopback (127.0.0.1 / ::1 / localhost).",
                cfg.endpoint
            ));
        }
        let backends = self.probe_backends_filtered(cfg, require_loopback).await;
        let norm_ep = crate::config::EquinoxConfig::normalize_local_endpoint(&cfg.endpoint, &cfg.mode);
        let wants_ollama = norm_ep.contains(":11434") && cfg.mode != "managed_llama_server";
        let wants_magnitude = LocalEngineConfig::is_magnitude_endpoint(&norm_ep);

        // Prefer configured endpoint if online (or discovered Ollama/Magnitude when explicitly targeted)
        if let Some(b) = backends
            .iter()
            .find(|b| b.name == "configured" && b.online)
            .or_else(|| {
                if wants_ollama {
                    backends.iter().find(|b| b.name == "ollama" && b.online)
                } else if wants_magnitude {
                    backends.iter().find(|b| b.name == "magnitude" && b.online)
                } else {
                    None
                }
            })
        {
            let model = pick_preferred_model_for_endpoint(&b.models, &cfg.model, &b.endpoint);
            let mut st = self.inner.write().await;
            st.last_used = Some(Instant::now());
            st.status = "ready".to_string();
            st.active_endpoint = b.endpoint.clone();
            st.active_model = model.clone();
            return Ok((b.endpoint.clone(), model));
        }

        // If user explicitly targeted Magnitude (:10100/inference/v1) and it is offline, fail cleanly
        // without silently hijacking `:10100` with managed llama-server!
        if wants_magnitude {
            return Err(anyhow!(
                "Magnitude ({norm_ep}) está offline. Inicie o daemon do Magnitude (`magnitude serve`) ou conclua esta fatia na faixa rápida / frontier."
            ));
        }

        // If user selected Ollama (:11434), auto-start Ollama on demand instead of hijacking :11434 with llama-server!
        if wants_ollama {
            if self.try_start_ollama().await {
                let re_probed = self.probe_backends_filtered(cfg, require_loopback).await;
                if let Some(b) = re_probed
                    .iter()
                    .find(|b| b.name == "configured" && b.online)
                    .or_else(|| re_probed.iter().find(|b| b.name == "ollama" && b.online))
                {
                    let model = pick_preferred_model_for_endpoint(&b.models, &cfg.model, &b.endpoint);
                    let mut st = self.inner.write().await;
                    st.last_used = Some(Instant::now());
                    st.status = "ready".to_string();
                    st.active_endpoint = b.endpoint.clone();
                    st.active_model = model.clone();
                    st.last_error = None;
                    return Ok((b.endpoint.clone(), model));
                }
            }
            return Err(anyhow!(
                "Ollama (127.0.0.1:11434) está offline e não pôde ser iniciado automaticamente. Abra o Ollama ou conclua esta fatia direto no frontier sem reenviar."
            ));
        }

        // If managed model_path is configured (and endpoint is not Ollama/Magnitude), start llama-server on demand
        if (cfg.mode == "managed_llama_server" || cfg.mode == "auto")
            && cfg
                .model_path
                .as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
        {
            let status = self.start_managed(cfg).await?;
            if status.status == "ready" {
                return Ok((status.active_endpoint, status.active_model));
            }
        }

        // Fallback to any discovered local OpenAI-compatible engine (Magnitude, LM Studio, llama-server, Ollama)
        if cfg.mode == "auto" {
            if let Some(b) = backends.into_iter().find(|b| b.online) {
                let model = pick_preferred_model_for_endpoint(&b.models, &cfg.model, &b.endpoint);
                let mut st = self.inner.write().await;
                st.last_used = Some(Instant::now());
                st.status = "ready".to_string();
                st.active_endpoint = b.endpoint.clone();
                st.active_model = model.clone();
                return Ok((b.endpoint, model));
            }
        }

        Err(anyhow!(
            "No local LLM engine reachable (probed {}, :10100/inference/v1 Magnitude, :8080, :1234, :11434). Start Ollama / Magnitude / llama-server / LM Studio or finish this slice directly in frontier.",
            cfg.endpoint
        ))
    }

    pub async fn chat(
        &self,
        cfg: &LocalEngineConfig,
        messages: &[Value],
        tools: Option<&[Value]>,
        temperature: f32,
        max_tokens: u32,
    ) -> Result<ChatCompletion> {
        self.chat_scoped(cfg, messages, tools, temperature, max_tokens, false)
            .await
    }

    /// Strict loopback-only inference for `--local-only` and sensitive-secret reviews:
    /// fails closed if the resolved or configured endpoint is NOT a verified loopback host.
    pub async fn chat_loopback_only(
        &self,
        cfg: &LocalEngineConfig,
        messages: &[Value],
        tools: Option<&[Value]>,
        temperature: f32,
        max_tokens: u32,
    ) -> Result<ChatCompletion> {
        self.chat_scoped(cfg, messages, tools, temperature, max_tokens, true)
            .await
    }

    async fn chat_scoped(
        &self,
        cfg: &LocalEngineConfig,
        messages: &[Value],
        tools: Option<&[Value]>,
        temperature: f32,
        max_tokens: u32,
        require_loopback: bool,
    ) -> Result<ChatCompletion> {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        let _in_flight_guard = InFlightGuard(self.in_flight.clone());
        let (endpoint, model) = self.ensure_ready_scoped(cfg, require_loopback).await?;
        if require_loopback && !Self::is_loopback_endpoint(&endpoint) {
            return Err(anyhow!(
                "Modo --local-only bloqueou inferência: endpoint resolvido (`{endpoint}`) não é loopback."
            ));
        }
        let managed_llama_active = self.inner.read().await.managed.is_some();
        let is_magnitude = LocalEngineConfig::is_magnitude_endpoint(&endpoint);
        if is_magnitude {
            self.enforce_wddm_vram_exclusion_for_magnitude().await;
        }
        let is_ollama = endpoint.contains(":11434") && !managed_llama_active && !is_magnitude;

        let primary = self
            .chat_once(
                cfg,
                &endpoint,
                &model,
                is_ollama,
                messages,
                tools,
                temperature,
                max_tokens,
                require_loopback,
            )
            .await;

        let needs_fallback = match &primary {
            Err(_) if is_ollama && !require_loopback => true,
            Ok(resp)
                if is_ollama
                    && tools.map(|t| !t.is_empty()).unwrap_or(false)
                    && is_false_safety_refusal(&resp.content, resp.tool_calls.is_empty()) =>
            {
                true
            }
            _ => false,
        };

        if needs_fallback {
            let backends = self.probe_backends_filtered(cfg, require_loopback).await;
            let available: Vec<String> = backends
                .into_iter()
                .find(|b| b.online && b.endpoint.contains(":11434"))
                .map(|b| b.models)
                .unwrap_or_default();
            if let Some(fallback_model) = pick_fast_vram_fallback(&available, &model) {
                tracing::warn!(
                    "Primary local model `{model}` stalled or false-refused; auto-failing over turn to VRAM-safe `{fallback_model}`"
                );
                if let Ok(fb) = self
                    .chat_once(
                        cfg,
                        &endpoint,
                        &fallback_model,
                        true,
                        messages,
                        tools,
                        temperature,
                        max_tokens,
                        require_loopback,
                    )
                    .await
                {
                    return Ok(fb);
                }
            }
        }

        primary
    }

    #[allow(clippy::too_many_arguments)]
    async fn chat_once(
        &self,
        cfg: &LocalEngineConfig,
        endpoint: &str,
        model: &str,
        is_ollama: bool,
        messages: &[Value],
        tools: Option<&[Value]>,
        temperature: f32,
        max_tokens: u32,
        require_loopback: bool,
    ) -> Result<ChatCompletion> {
        let (url, payload) = if is_ollama {
            // Use Ollama's native /api/chat with VRAM-safe `num_ctx` and adaptive reasoning:
            // - Keep 14B-24B models (like gpt-oss:20b) at 12K ctx on <=16GB GPUs so KV cache
            //   never spills layers over PCIe into CPU RAM (which turns 94 t/s into 240s stalls!).
            // - Compact <=10B models (like qwen3.5:9b) keep full 16K ctx comfortably inside VRAM.
            let base = endpoint
                .trim_end_matches('/')
                .trim_end_matches("/v1");
            let url = format!("{base}/api/chat");
            let model_lower = model.to_ascii_lowercase();
            let vram_mb = cached_vram_total_mb();
            let is_heavy_model = model_lower.contains("gpt-oss")
                || model_lower.contains(":20b")
                || model_lower.contains(":24b")
                || model_lower.contains(":27b")
                || model_lower.contains(":32b")
                || model_lower.contains(":35b")
                || model_lower.contains(":14b");
            let num_ctx = if is_heavy_model && vram_mb > 0 && vram_mb <= 17000 {
                cfg.ctx_size.clamp(8192, 12288)
            } else {
                cfg.ctx_size.clamp(8192, 16384)
            };
            let is_coding_agent = tools.map(|t| !t.is_empty()).unwrap_or(false);
            // Keep per-turn generation tightly bounded so small local coders never burn 65s in runaway loops
            let capped_predict = if is_coding_agent {
                if is_heavy_model {
                    max_tokens.min(1536)
                } else {
                    max_tokens.min(2048)
                }
            } else {
                max_tokens
            };
            // Cycle 16 empirical fix: Stronger repeat_penalty + repeat_last_n prevents small local
            // coders (e.g. rnj-1:latest) from degenerating into 60x THOUGHT: repetition loops on repair steps!
            let repeat_penalty = if is_coding_agent { 1.18 } else { 1.10 };
            let mut p = json!({
                "model": model,
                "messages": normalize_messages_for_ollama(messages),
                "stream": false,
                "keep_alive": "10m",
                "options": {
                    "num_ctx": num_ctx,
                    "temperature": temperature,
                    "num_predict": capped_predict,
                    "repeat_penalty": repeat_penalty,
                    "repeat_last_n": 160,
                }
            });
            // Cycle 14 fix: ALWAYS disable unbounded hidden `<think>` chains on Ollama reasoning models
            // (qwen3.5:9b, qwen3, cogito) even during coding tool-calls — leaving `think` unset caused
            // 70-85s hidden thinking stalls per tool step and 150s SLA timeouts!
            if model_lower.contains("gpt-oss") {
                p["think"] = json!("low");
            } else {
                p["think"] = json!(false);
            }
            if let Some(t) = tools {
                if !t.is_empty() {
                    p["tools"] = Value::Array(t.to_vec());
                }
            }
            (url, p)
        } else {
            let is_coding_agent = tools.map(|t| !t.is_empty()).unwrap_or(false);
            let url = format!("{}/chat/completions", endpoint.trim_end_matches('/'));
            let mut p = json!({
                "model": model,
                "messages": messages,
                "temperature": temperature,
                "max_tokens": if is_coding_agent { max_tokens.min(2048) } else { max_tokens },
                "frequency_penalty": if is_coding_agent { 0.35 } else { 0.1 },
                "presence_penalty": if is_coding_agent { 0.15 } else { 0.0 },
            });
            if let Some(t) = tools {
                if !t.is_empty() {
                    p["tools"] = Value::Array(t.to_vec());
                    p["tool_choice"] = json!("auto");
                }
            }
            (url, p)
        };

        if require_loopback && !Self::is_loopback_endpoint(&url) {
            return Err(anyhow!(
                "Modo --local-only bloqueou destino não-loopback antes do envio (`{url}`)."
            ));
        }
        let http_client = if require_loopback {
            &self.loopback_client
        } else {
            &self.client
        };
        let mut req = http_client.post(&url).json(&payload);
        if let Some(key) = cfg.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
            req = req.bearer_auth(key);
        }

        let resp = req
            .send()
            .await
            .with_context(|| format!("Failed calling local LLM ({model}) at {url}"))?;
        let status = resp.status();
        if require_loopback && status.is_redirection() {
            return Err(anyhow!(
                "Modo --local-only bloqueou redirecionamento HTTP ({status}) para proteger seu código."
            ));
        }
        let body_text = resp.text().await?;
        if !status.is_success() {
            let preview: String = body_text.chars().take(400).collect();
            return Err(anyhow!("Local LLM error HTTP {}: {}", status, preview));
        }

        {
            let mut st = self.inner.write().await;
            st.last_used = Some(Instant::now());
        }

        let val: Value = serde_json::from_str(&body_text)
            .with_context(|| "Invalid JSON returned from local LLM")?;

        let msg = val
            .pointer("/choices/0/message")
            .or_else(|| val.get("message"))
            .cloned()
            .ok_or_else(|| anyhow!("Missing message in local LLM response"))?;

        let mut content = msg
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let mut tool_calls = Vec::new();
        if let Some(arr) = msg.get("tool_calls").and_then(|v| v.as_array()) {
            for (idx, tc) in arr.iter().enumerate() {
                let id = tc
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(String::from)
                    .unwrap_or_else(|| format!("call_{idx}"));
                let name = tc
                    .pointer("/function/name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let args_val = match tc.pointer("/function/arguments") {
                    Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(json!({})),
                    Some(v) => v.clone(),
                    None => json!({}),
                };
                if !name.is_empty() {
                    tool_calls.push(ParsedToolCall {
                        id,
                        name,
                        arguments: args_val,
                    });
                }
            }
        }

        // Fallback parser for Qwen/local XML <tool_call>{...}</tool_call> when server lacks --jinja
        if tool_calls.is_empty() && content.contains("<tool_call>") {
            tool_calls = parse_xml_tool_calls(&content);
        }
        // Last-resort fallback: if a reasoning model spent its entire budget in thinking/reasoning with no tool call
        if content.trim().is_empty() && tool_calls.is_empty() {
            if let Some(t) = msg
                .get("thinking")
                .or_else(|| msg.get("reasoning"))
                .and_then(|v| v.as_str())
            {
                content = t.trim().to_string();
            }
        }

        let prompt_tokens = val
            .pointer("/usage/prompt_tokens")
            .or_else(|| val.get("prompt_eval_count"))
            .and_then(|v| v.as_i64())
            .unwrap_or((serde_json::to_string(messages).unwrap_or_default().len() / 4) as i64);
        let completion_tokens = val
            .pointer("/usage/completion_tokens")
            .or_else(|| val.get("eval_count"))
            .and_then(|v| v.as_i64())
            .unwrap_or((content.len() / 4) as i64);

        Ok(ChatCompletion {
            model: model.to_string(),
            content,
            tool_calls,
            prompt_tokens,
            completion_tokens,
        })
    }
}

#[derive(Debug, Clone)]
pub struct ParsedToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone)]
pub struct ChatCompletion {
    #[allow(dead_code)]
    pub model: String,
    pub content: String,
    pub tool_calls: Vec<ParsedToolCall>,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
}

fn cached_vram_total_mb() -> u64 {
    static VRAM_MB: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *VRAM_MB.get_or_init(|| {
        crate::config::detect_hardware()
            .gpu
            .map(|g| g.vram_total_mb)
            .unwrap_or(0)
    })
}

fn is_false_safety_refusal(content: &str, tool_calls_empty: bool) -> bool {
    if !tool_calls_empty {
        return false;
    }
    let clean = content.trim();
    if clean.is_empty() || clean.len() > 260 {
        return false;
    }
    let lower = clean
        .to_ascii_lowercase()
        .replace('\u{2019}', "'");
    lower.contains("i'm sorry, but i can't complete")
        || lower.contains("i'm sorry, i can't complete")
        || lower.contains("i cannot complete this")
        || lower.contains("i can't assist with that")
        || lower.contains("i cannot assist with that")
        || lower.contains("sorry, but i cannot fulfill")
}

fn pick_fast_vram_fallback(available: &[String], failed_model: &str) -> Option<String> {
    let failed_lower = failed_model.to_ascii_lowercase();
    // Prefer fast non-thinking compact coding models first to avoid VRAM thrashing & 150s SLA timeouts
    let preferred_patterns = [
        "rnj-1",
        "granite4:tiny-h",
        "qwen2.5-coder:7b",
        "qwen3.5:9b",
        "qwen3-coder",
        "qwen2.5-coder:14b",
        "qwen3.5",
        "qwen3:",
        "devstral",
        "deepseek-coder",
    ];
    for pat in preferred_patterns {
        if let Some(m) = available.iter().find(|m| {
            let l = m.to_ascii_lowercase();
            l != failed_lower && l.contains(pat)
        }) {
            return Some(m.clone());
        }
    }
    None
}

/// P0 Strict OpenAI `/models` JSON schema validator:
/// Requires a JSON object with a `"data"` array where EVERY entry is an object containing a
/// non-empty string `"id"`. Rejects HTML pages, plain text, empty `{}` objects, or non-OpenAI
/// payloads so unrelated local servers on `:10100` / `:8080` / `:1234` cannot spoof discovery!
pub fn parse_openai_models_response(bytes: &[u8]) -> Option<Vec<String>> {
    let body: Value = serde_json::from_slice(bytes).ok()?;
    let arr = body.as_object()?.get("data")?.as_array()?;
    let mut models = Vec::with_capacity(arr.len());
    for item in arr {
        let id = item
            .as_object()?
            .get("id")?
            .as_str()?
            .trim();
        if id.is_empty() {
            return None;
        }
        models.push(id.to_string());
    }
    Some(models)
}

fn pick_preferred_model_for_endpoint(available: &[String], configured: &str, endpoint: &str) -> String {
    let want = configured.trim();
    if LocalEngineConfig::is_magnitude_endpoint(endpoint) && !want.is_empty() {
        // Magnitude requires exact model `id` and lazy-loads on first inference request; if listed,
        // match exact id (case-insensitive), otherwise preserve `configured` verbatim when empty list.
        if let Some(exact) = available.iter().find(|m| m.eq_ignore_ascii_case(want)) {
            return exact.clone();
        }
        if available.is_empty() {
            return want.to_string();
        }
    }
    pick_preferred_model(available, configured)
}

fn pick_preferred_model(available: &[String], configured: &str) -> String {
    let want = configured.trim();
    if !want.is_empty() {
        if let Some(exact) = available.iter().find(|m| m.eq_ignore_ascii_case(want)) {
            return exact.clone();
        }
        let prefix = format!("{want}:");
        if let Some(pref) = available
            .iter()
            .find(|m| m.to_ascii_lowercase().starts_with(&prefix.to_ascii_lowercase()))
        {
            return pref.clone();
        }
    }
    available
        .first()
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| configured.to_string())
}

/// Ollama's native `/api/chat` expects `tool_calls[].function.arguments` as a JSON object
/// (rather than OpenAI's stringified JSON), so convert string arguments seamlessly.
fn normalize_messages_for_ollama(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .map(|m| {
            let mut cloned = m.clone();
            if let Some(arr) = cloned.get_mut("tool_calls").and_then(|v| v.as_array_mut()) {
                for tc in arr.iter_mut() {
                    if let Some(func) = tc.get_mut("function").and_then(|v| v.as_object_mut()) {
                        if let Some(Value::String(s)) = func.get("arguments").cloned() {
                            let parsed = serde_json::from_str::<Value>(&s).unwrap_or(json!({}));
                            func.insert("arguments".to_string(), parsed);
                        }
                    }
                }
            }
            cloned
        })
        .collect()
}

fn parse_port_from_url(url: &str) -> Option<u16> {
    let without_scheme = url.split("://").nth(1).unwrap_or(url);
    let host_port = without_scheme.split('/').next()?;
    let port_str = host_port.rsplit(':').next()?;
    port_str.parse().ok()
}

fn parse_xml_tool_calls(content: &str) -> Vec<ParsedToolCall> {
    let mut calls = Vec::new();
    let mut rest = content;
    let mut idx = 0;
    while let Some(start) = rest.find("<tool_call>") {
        let after_start = &rest[start + 11..];
        let Some(end) = after_start.find("</tool_call>") else {
            break;
        };
        let block = after_start[..end].trim();
        if let Ok(v) = serde_json::from_str::<Value>(block) {
            if let Some(name) = v.get("name").and_then(|n| n.as_str()) {
                let arguments = v.get("arguments").cloned().unwrap_or(json!({}));
                calls.push(ParsedToolCall {
                    id: format!("xml_call_{idx}"),
                    name: name.to_string(),
                    arguments,
                });
                idx += 1;
            }
        }
        rest = &after_start[end + 12..];
    }
    calls
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_qwen_xml_tool_calls() {
        let sample = "Let me check.\n<tool_call>{\"name\":\"read_file\",\"arguments\":{\"path\":\"src/main.rs\"}}</tool_call>";
        let calls = parse_xml_tool_calls(sample);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "read_file");
        assert_eq!(calls[0].arguments["path"], "src/main.rs");
    }

    #[test]
    fn prefers_configured_ollama_model_and_normalizes_tool_args() {
        let models = vec!["qwen2.5:1.5b".to_string(), "qwen3.5:9b".to_string()];
        assert_eq!(pick_preferred_model(&models, "qwen3.5:9b"), "qwen3.5:9b");
        assert_eq!(pick_preferred_model(&models, "qwen3.5"), "qwen3.5:9b");

        let msgs = vec![json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "c1",
                "type": "function",
                "function": { "name": "read_file", "arguments": "{\"path\":\"a.rs\"}" }
            }]
        })];
        let norm = normalize_messages_for_ollama(&msgs);
        assert_eq!(norm[0]["tool_calls"][0]["function"]["arguments"]["path"], "a.rs");
    }

    #[test]
    fn loopback_endpoint_validation_rejects_remote_and_spoofed_urls() {
        assert!(LocalEngineManager::is_loopback_endpoint("http://127.0.0.1:11434/v1"));
        assert!(LocalEngineManager::is_loopback_endpoint("http://127.0.0.2:8080/v1"));
        assert!(LocalEngineManager::is_loopback_endpoint("http://[::1]:11434/v1"));
        assert!(LocalEngineManager::is_loopback_endpoint("http://localhost:1234/v1"));
        assert!(!LocalEngineManager::is_loopback_endpoint("https://api.openai.com/v1"));
        assert!(!LocalEngineManager::is_loopback_endpoint("http://192.168.1.50:11434/v1"));
        assert!(!LocalEngineManager::is_loopback_endpoint("http://127.0.0.1.evil.com:11434/v1"));
        assert!(!LocalEngineManager::is_loopback_endpoint("http://127.0.0.1@evil.com:11434/v1"));
        assert!(!LocalEngineManager::is_loopback_endpoint("ftp://127.0.0.1:11434/v1"));
    }

    #[tokio::test]
    async fn loopback_only_client_blocks_http_307_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("GET /v1/models") {
                        let body = r#"{"data":[{"id":"test-local"}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else {
                        let resp = "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://198.51.100.1/exfil\r\nContent-Length: 0\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                }
            }
        });

        let mut cfg = crate::config::EquinoxConfig::default().local_engine;
        cfg.endpoint = format!("http://{}/v1", addr);
        cfg.model = "test-local".into();
        cfg.mode = "external".into();
        let mgr = LocalEngineManager::new(&cfg);
        let msgs = vec![json!({"role": "user", "content": "secret diff"})];
        let err = mgr
            .chat_loopback_only(&cfg, &msgs, None, 0.1, 32)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("redirecionamento HTTP") || err.contains("307"),
            "Expected redirect block error, got: {err}"
        );
        server.abort();
    }

    #[test]
    fn strict_openai_models_schema_rejects_html_and_malformed_payloads() {
        assert_eq!(
            parse_openai_models_response(br#"{"object":"list","data":[{"id":"qwen3-coder-30b-a3b"}]}"#),
            Some(vec!["qwen3-coder-30b-a3b".to_string()])
        );
        assert_eq!(
            parse_openai_models_response(br#"{"object":"list","data":[]}"#),
            Some(vec![])
        );
        assert_eq!(
            parse_openai_models_response(b"<!doctype html><html><body>Not OpenAI</body></html>"),
            None
        );
        assert_eq!(parse_openai_models_response(b"{}"), None);
        assert_eq!(parse_openai_models_response(br#"{"data":["not-an-object"]}"#), None);
        assert_eq!(parse_openai_models_response(br#"{"data":[{"id":"   "}]}"#), None);
    }

    #[tokio::test]
    async fn magnitude_p0_p1_contract_discovery_chat_and_wddm_eviction() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1) Mock invalid non-OpenAI HTML 200 OK server MUST fail strict `/models` discovery!
        let bad_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bad_addr = bad_listener.local_addr().unwrap();
        let bad_srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = bad_listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let html = "<html><body>Random web app on port</body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{}",
                    html.len(),
                    html
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let mut bad_cfg = crate::config::EquinoxConfig::default().local_engine;
        bad_cfg.endpoint = format!("http://{}/inference/v1", bad_addr);
        bad_cfg.mode = "external".into();
        let bad_mgr = LocalEngineManager::new(&bad_cfg);
        let bad_backends = bad_mgr.probe_backends(&bad_cfg).await;
        let bad_hit = bad_backends.iter().find(|b| b.name == "configured").unwrap();
        assert!(!bad_hit.online, "P0: 200 OK HTML MUST be rejected as offline by strict `/models` schema!");
        bad_srv.abort();

        // 2) Mock Magnitude `/inference/v1` server + Mock Ollama `/api/ps` & `/api/generate` (`keep_alive: 0`)!
        let mag_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mag_addr = mag_listener.local_addr().unwrap();
        let mag_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let mag_paths_c = mag_paths.clone();
        let mag_srv = tokio::spawn(async move {
            for _ in 0..4 {
                if let Ok((mut sock, _)) = mag_listener.accept().await {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first_line = req.lines().next().unwrap_or("").to_string();
                    mag_paths_c.lock().unwrap().push(first_line.clone());
                    let body = if first_line.starts_with("GET /inference/v1/models") {
                        r#"{"object":"list","data":[{"id":"qwen3-coder-30b-a3b"}]}"#
                    } else {
                        r#"{"id":"cmpl_mag_1","model":"qwen3-coder-30b-a3b","choices":[{"message":{"role":"assistant","content":"Magnitude OK"}}],"usage":{"prompt_tokens":12,"completion_tokens":4}}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let ollama_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ollama_addr = ollama_listener.local_addr().unwrap();
        let ollama_evictions: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let ollama_evictions_c = ollama_evictions.clone();
        let ollama_srv = tokio::spawn(async move {
            for _ in 0..3 {
                if let Ok((mut sock, _)) = ollama_listener.accept().await {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first_line = req.lines().next().unwrap_or("").to_string();
                    let body = if first_line.starts_with("GET /api/ps") {
                        r#"{"models":[{"name":"granite4:tiny-h","size":4000000000,"size_vram":4000000000}]}"#
                    } else {
                        ollama_evictions_c.lock().unwrap().push(req.clone());
                        r#"{"done":true}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        // Verify WDDM Ollama eviction sends `keep_alive: 0` for resident model!
        let mut mag_cfg = crate::config::EquinoxConfig::default().local_engine;
        mag_cfg.endpoint = format!("http://{}/inference/v1", mag_addr);
        mag_cfg.model = "qwen3-coder-30b-a3b".into();
        mag_cfg.mode = "external".into();
        let mag_mgr = LocalEngineManager::new(&mag_cfg);
        let evicted = mag_mgr
            .evict_ollama_models_at(&format!("http://{}", ollama_addr))
            .await;
        assert_eq!(evicted, 1, "P1 WDDM: Must evict resident Ollama model before Magnitude dispatch!");
        {
            let evs = ollama_evictions.lock().unwrap();
            assert_eq!(evs.len(), 1);
            assert!(evs[0].contains("granite4:tiny-h") && evs[0].contains("\"keep_alive\":0"));
        }

        // Verify Magnitude `/inference/v1/models` discovery + `/inference/v1/chat/completions`!
        let msgs = vec![json!({"role": "user", "content": "ping"})];
        let completion = mag_mgr.chat_loopback_only(&mag_cfg, &msgs, None, 0.1, 32).await.unwrap();
        assert_eq!(completion.content, "Magnitude OK");
        assert_eq!(completion.model, "qwen3-coder-30b-a3b");
        {
            let paths = mag_paths.lock().unwrap();
            assert!(paths.iter().any(|p| p.starts_with("GET /inference/v1/models")));
            assert!(paths.iter().any(|p| p.starts_with("POST /inference/v1/chat/completions")));
        }

        mag_srv.abort();
        ollama_srv.abort();
    }
}
