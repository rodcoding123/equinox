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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveGpuLane {
    None,
    Ollama,
    ManagedLlama,
    Magnitude,
    Other,
}

struct ResidencyState {
    active_lane: ActiveGpuLane,
    owned_ollama_models: std::collections::HashSet<String>,
}

#[derive(Clone)]
pub struct LocalEngineManager {
    client: Client,
    /// Dedicated strictly-local HTTP transport: zero redirects (`Policy::none()`) & zero proxy env vars (`.no_proxy()`).
    loopback_client: Client,
    inner: Arc<RwLock<InnerState>>,
    start_lock: Arc<Mutex<()>>,
    /// H-04: Unified GPU residency coordinator shared by workers, compression, shadow review, Arena, and AutoResearch.
    /// Compatible concurrent requests hold READ guards; incompatible backend transitions take a WRITE guard
    /// (waiting for active requests to finish, verifying eviction, and atomically downgrading to READ).
    residency_lock: Arc<RwLock<ResidencyState>>,
    in_flight: Arc<AtomicUsize>,
    /// H-07: Optional injected hardware VRAM total (MiB) and Ollama base URL for isolated deterministic tests.
    vram_override_mb: Option<u64>,
    ollama_base_override: Option<String>,
}

struct InFlightGuard(Arc<AtomicUsize>);
impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// M-02: Streaming bounded HTTP body reader that rejects excessive declared `Content-Length`
/// immediately and stops reading as soon as cumulative bytes exceed `max_bytes`.
pub async fn read_response_bytes_bounded(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return None;
        }
    }
    let mut out = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return None;
        }
        out.extend_from_slice(&chunk);
    }
    Some(out)
}

/// Derives `scheme://host:port` base origin from an OpenAI-compatible Ollama endpoint (e.g. `http://127.0.0.1:11434/v1` -> `http://127.0.0.1:11434`).
pub fn endpoint_origin_base(endpoint: &str) -> Option<String> {
    let url = LocalEngineConfig::parse_http_endpoint_url(endpoint).ok()?;
    let host = url.host_str()?;
    let mut base = format!("{}://{}", url.scheme(), host);
    if let Some(port) = url.port() {
        base.push(':');
        base.push_str(&port.to_string());
    }
    Some(base)
}

impl LocalEngineManager {
    pub fn new(cfg: &LocalEngineConfig) -> Self {
        Self::new_with_overrides(cfg, None, None)
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(
        cfg: &LocalEngineConfig,
        vram_override_mb: Option<u64>,
        ollama_base_override: Option<String>,
    ) -> Self {
        Self::new_with_overrides(cfg, vram_override_mb, ollama_base_override)
    }

    fn new_with_overrides(
        cfg: &LocalEngineConfig,
        vram_override_mb: Option<u64>,
        ollama_base_override: Option<String>,
    ) -> Self {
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
            residency_lock: Arc::new(RwLock::new(ResidencyState {
                active_lane: ActiveGpuLane::None,
                owned_ollama_models: std::collections::HashSet::new(),
            })),
            in_flight: Arc::new(AtomicUsize::new(0)),
            vram_override_mb,
            ollama_base_override,
        }
    }

    /// Returns true ONLY when `endpoint` strictly targets a loopback host (`127.x.x.x`, `::1`, or `localhost`),
    /// with no userinfo, query string, or fragment (`H-01`).
    pub fn is_loopback_endpoint(endpoint: &str) -> bool {
        LocalEngineConfig::parse_http_endpoint_url(endpoint)
            .map(|u| LocalEngineConfig::is_loopback_url(&u))
            .unwrap_or(false)
    }

    #[cfg(test)]
    pub async fn probe_backends(&self, cfg: &LocalEngineConfig) -> Vec<DiscoveredBackend> {
        self.probe_backends_filtered(cfg, false).await
    }

    /// H-06 + M-09: Strictly loopback-only backend discovery for local shootouts and `--local-only` flows.
    pub async fn probe_backends_loopback(&self, cfg: &LocalEngineConfig) -> Vec<DiscoveredBackend> {
        self.probe_backends_filtered(cfg, true).await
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

        // H-01: Always use no-redirect, no-proxy transport for loopback targets!
        let loopback_probe = Client::builder()
            .timeout(Duration::from_millis(900))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap_or_else(|_| self.loopback_client.clone());
        let remote_probe = Client::builder()
            .timeout(Duration::from_millis(900))
            .build()
            .unwrap_or_else(|_| self.client.clone());

        let mut handles = Vec::new();
        for (name, ep) in candidates {
            let c = if loopback_only || Self::is_loopback_endpoint(&ep) {
                loopback_probe.clone()
            } else {
                remote_probe.clone()
            };
            handles.push(tokio::spawn(async move {
                let t0 = Instant::now();
                let url = format!("{}/models", ep.trim_end_matches('/'));
                match c.get(&url).send().await {
                    Ok(resp) if resp.status().is_success() => {
                        // P0 + M-02: Streaming bounded `/models` JSON schema validation (<= 2 MiB, <= 256 models).
                        let valid_models = read_response_bytes_bounded(resp, 2 * 1024 * 1024)
                            .await
                            .and_then(|bytes| parse_openai_models_response(&bytes));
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
        self.status_scoped(cfg, false).await
    }

    /// M-05: Scoped status check propagating `loopback_only` so `--local-only` NEVER probes remote origins.
    pub async fn status_scoped(
        &self,
        cfg: &LocalEngineConfig,
        loopback_only: bool,
    ) -> EngineRuntimeStatus {
        let backends = self.probe_backends_filtered(cfg, loopback_only).await;
        let mut st = self.inner.write().await;

        // Clean up exited managed process if any
        if let Some(m) = st.managed.as_mut() {
            if let Ok(Some(_)) = m.child.try_wait() {
                st.managed = None;
                st.status = "idle_unloaded".to_string();
            }
        }

        let configured_ep = crate::config::EquinoxConfig::normalize_local_endpoint(&cfg.endpoint, &cfg.mode);
        let any_online = backends
            .iter()
            .find(|b| b.online && b.endpoint.eq_ignore_ascii_case(&configured_ep))
            .or_else(|| {
                if cfg.mode == "managed_llama_server" || LocalEngineConfig::is_magnitude_endpoint(&configured_ep) {
                    None
                } else {
                    backends.iter().find(|b| b.online)
                }
            });
        if let Some(online) = any_online {
            st.status = "ready".to_string();
            st.active_endpoint = online.endpoint.clone();
            st.active_model = resolve_model_for_endpoint(&online.models, &cfg.model, &online.endpoint, false)
                .unwrap_or_else(|_| cfg.model.clone());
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

    /// H-03: Verifies whether the EXACT target `cfg.model` is ACTUALLY resident in memory on its backend
    /// (distinct from daemon `/models` reachability!). Cold/lazy Magnitude models ALWAYS return `false`
    /// so spill-aware RAM admission is never bypassed!
    pub async fn is_model_resident(&self, cfg: &LocalEngineConfig) -> bool {
        let norm_ep = crate::config::EquinoxConfig::normalize_local_endpoint(&cfg.endpoint, &cfg.mode);
        let want_model = cfg.model.trim();
        if want_model.is_empty() {
            return false;
        }
        // Magnitude lazy-loads & tiers MoE weights dynamically — never exempt from cold-load RAM guard.
        if LocalEngineConfig::is_magnitude_endpoint(&norm_ep) {
            return false;
        }
        // Managed llama-server: resident ONLY if managed child is alive and loaded with this exact model.
        if cfg.mode == "managed_llama_server" || LocalEngineConfig::is_llama_server_endpoint(&norm_ep) {
            let mut st = self.inner.write().await;
            if let Some(m) = st.managed.as_mut() {
                if let Ok(Some(_)) = m.child.try_wait() {
                    st.managed = None;
                    st.status = "idle_unloaded".to_string();
                    return false;
                }
                return st.status == "ready" && st.active_model.eq_ignore_ascii_case(want_model);
            }
            return false;
        }
        // Ollama: inspect bounded `/api/ps` on the resolved Ollama origin!
        if LocalEngineConfig::is_ollama_endpoint(&norm_ep) {
            if cfg!(test) && self.ollama_base_override.is_none() {
                // In tests, only query explicit non-default ephemeral mock ports.
                if norm_ep.contains(":11434") {
                    return false;
                }
            }
            let base = self
                .ollama_base_override
                .clone()
                .or_else(|| endpoint_origin_base(&norm_ep));
            if let Some(base) = base {
                if let Ok(loaded) = self.list_ollama_resident_models(&base).await {
                    return loaded.iter().any(|m| ollama_model_matches(m, want_model));
                }
            }
            return false;
        }
        false
    }

    pub async fn start_managed(&self, cfg: &LocalEngineConfig) -> Result<EngineRuntimeStatus> {
        self.start_managed_scoped(cfg, false).await
    }

    pub async fn start_managed_scoped(
        &self,
        cfg: &LocalEngineConfig,
        loopback_only: bool,
    ) -> Result<EngineRuntimeStatus> {
        if loopback_only && !Self::is_loopback_endpoint(&cfg.endpoint) {
            return Err(anyhow!(
                "Modo --local-only bloqueou inicialização gerenciada: endpoint (`{}`) não é loopback.",
                cfg.endpoint
            ));
        }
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
                    return Ok(self.status_scoped(cfg, loopback_only).await);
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

        Ok(self.status_scoped(cfg, loopback_only).await)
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
        self.ensure_ready_scoped(cfg, false, false).await
    }

    fn effective_vram_mb(&self) -> Option<u64> {
        self.vram_override_mb
            .or_else(|| crate::config::detect_hardware().gpu.map(|g| g.vram_total_mb))
    }

    fn ollama_base_for_eviction(&self, cfg: &LocalEngineConfig) -> Option<String> {
        if let Some(ref ov) = self.ollama_base_override {
            return Some(ov.trim_end_matches('/').to_string());
        }
        // H-07: Never silently contact the real production `127.0.0.1:11434` daemon during unit/integration tests!
        if cfg!(test) {
            return None;
        }
        if LocalEngineConfig::is_ollama_endpoint(&cfg.endpoint) {
            if let Some(b) = endpoint_origin_base(&cfg.endpoint) {
                return Some(b);
            }
        }
        Some("http://127.0.0.1:11434".to_string())
    }

    /// M-02: Bounded, no-redirect, no-proxy `/api/ps` reader (max 512 KiB).
    async fn list_ollama_resident_models(&self, ollama_base: &str) -> Result<Vec<String>> {
        let base = ollama_base.trim_end_matches('/');
        let client = Client::builder()
            .timeout(Duration::from_millis(1200))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap_or_else(|_| self.loopback_client.clone());
        let resp = client.get(format!("{base}/api/ps")).send().await?;
        if !resp.status().is_success() {
            return Err(anyhow!("Ollama /api/ps retornou HTTP {}", resp.status()));
        }
        let bytes = read_response_bytes_bounded(resp, 512 * 1024)
            .await
            .ok_or_else(|| anyhow!("Ollama /api/ps excedeu o limite seguro de 512 KiB"))?;
        let body: Value = serde_json::from_slice(&bytes)?;
        let loaded: Vec<String> = body
            .get("models")
            .and_then(|m| m.as_array())
            .map(|arr| {
                arr.iter()
                    .take(128)
                    .filter_map(|item| {
                        item.get("name")
                            .or_else(|| item.get("model"))
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && s.len() <= 256)
                            .map(str::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(loaded)
    }

    /// P1 + H-04 WDDM Mutual VRAM Exclusion: evicts ONLY Equinox-owned Ollama models (or all when
    /// `owned_filter` is `None`) at `ollama_base`, verifying via follow-up `/api/ps` that evicted
    /// models were actually unloaded. Refuses to kill externally-owned Ollama models!
    async fn evict_ollama_models_at(
        &self,
        ollama_base: &str,
        owned_filter: Option<&std::collections::HashSet<String>>,
    ) -> Result<usize> {
        let base = ollama_base.trim_end_matches('/');
        let loaded = match self.list_ollama_resident_models(base).await {
            Ok(v) => v,
            Err(_) => return Ok(0), // Ollama daemon unreachable / offline -> nothing resident
        };
        if loaded.is_empty() {
            return Ok(0);
        }

        let mut to_evict = Vec::new();
        let mut external_models = Vec::new();
        for model_name in loaded {
            let is_owned = match owned_filter {
                None => true,
                Some(set) => set.iter().any(|owned| ollama_model_matches(&model_name, owned)),
            };
            if is_owned {
                to_evict.push(model_name);
            } else {
                external_models.push(model_name);
            }
        }

        let client = Client::builder()
            .timeout(Duration::from_millis(2000))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap_or_else(|_| self.loopback_client.clone());

        let mut evicted = 0usize;
        let mut failed = Vec::new();
        for model_name in &to_evict {
            let res = client
                .post(format!("{base}/api/generate"))
                .json(&json!({ "model": model_name, "keep_alive": 0 }))
                .send()
                .await;
            if res.map(|r| r.status().is_success()).unwrap_or(false) {
                evicted += 1;
            } else {
                failed.push(model_name.clone());
            }
        }

        if !failed.is_empty() {
            return Err(anyhow!(
                "WDDM VRAM guard falhou ao descarregar modelo(s) Ollama [{}] em {base} antes de acionar Magnitude.",
                failed.join(", ")
            ));
        }

        if !external_models.is_empty() {
            return Err(anyhow!(
                "WDDM VRAM guard bloqueou Magnitude: modelo(s) externo(s) no Ollama [{}] pertencem a outro processo em GPU <=16 GB. Descarregue-o manualmente (`ollama stop`) para evitar PCIe thrashing.",
                external_models.join(", ")
            ));
        }

        // Verify eviction via follow-up `/api/ps` (never silently proceed if weights remain resident!)
        if evicted > 0 {
            if let Ok(still_loaded) = self.list_ollama_resident_models(base).await {
                let remaining_owned: Vec<String> = still_loaded
                    .into_iter()
                    .filter(|m| to_evict.iter().any(|t| ollama_model_matches(m, t)))
                    .collect();
                if !remaining_owned.is_empty() {
                    return Err(anyhow!(
                        "WDDM VRAM guard: modelo(s) Ollama [{}] permaneceram residentes após keep_alive=0 em {base}.",
                        remaining_owned.join(", ")
                    ));
                }
            }
        }
        Ok(evicted)
    }

    /// H-04: Acquires a GPU residency read guard for `target_lane`, serializing incompatible transitions
    /// under `residency_lock.write().await` so concurrent fast/coder/shootout requests NEVER evict each other
    /// mid-flight, eviction runs ONCE per lane switch (not on every turn), and reverse transitions wait for
    /// Magnitude turns to finish before Ollama/llama-server reloads!
    async fn acquire_gpu_residency_guard(
        &self,
        cfg: &LocalEngineConfig,
        target_lane: ActiveGpuLane,
        active_model: &str,
    ) -> Result<tokio::sync::RwLockReadGuard<'_, ResidencyState>> {
        let vram_mb = self.effective_vram_mb();
        let needs_mutual_exclusion = vram_mb.map(|v| v <= 17_408).unwrap_or(true);

        // Fast read path: lane already matches (and for Ollama, model already tracked as owned).
        {
            let r = self.residency_lock.read().await;
            let ollama_tracked = target_lane != ActiveGpuLane::Ollama
                || r.owned_ollama_models
                    .iter()
                    .any(|m| ollama_model_matches(m, active_model));
            let compatible = if !needs_mutual_exclusion {
                ollama_tracked
            } else {
                r.active_lane == target_lane && ollama_tracked
            };
            if compatible {
                return Ok(r);
            }
        }

        // Slow transition path: acquire exclusive WRITE lock (waits for ALL active in-flight read guards!).
        let mut w = self.residency_lock.write().await;

        if target_lane == ActiveGpuLane::Ollama && !active_model.trim().is_empty() {
            w.owned_ollama_models.insert(active_model.trim().to_string());
        }

        if needs_mutual_exclusion && w.active_lane != target_lane {
            match target_lane {
                ActiveGpuLane::Magnitude => {
                    let stopped_llama = self.unload_managed().await.unwrap_or(false);
                    let mut evicted_ollama = 0usize;
                    if let Some(ollama_base) = self.ollama_base_for_eviction(cfg) {
                        // Own both models Equinox has loaded in this process AND configured primary/coder Ollama models.
                        let mut owned = w.owned_ollama_models.clone();
                        if LocalEngineConfig::is_ollama_endpoint(&cfg.endpoint) && !cfg.model.trim().is_empty() {
                            owned.insert(cfg.model.trim().to_string());
                        }
                        evicted_ollama = self
                            .evict_ollama_models_at(&ollama_base, Some(&owned))
                            .await?;
                    }
                    if stopped_llama || evicted_ollama > 0 {
                        tracing::info!(
                            stopped_llama,
                            evicted_ollama,
                            vram_mb = ?vram_mb,
                            "WDDM Mutual VRAM Exclusion: verified free GPU before transitioning to Magnitude"
                        );
                    }
                }
                ActiveGpuLane::Ollama | ActiveGpuLane::ManagedLlama => {
                    if w.active_lane == ActiveGpuLane::Magnitude {
                        tracing::info!(
                            from = ?w.active_lane,
                            to = ?target_lane,
                            "GPU Residency Coordinator: Magnitude turns drained; transitioning back to fast lane"
                        );
                    }
                    if target_lane == ActiveGpuLane::Ollama {
                        let _ = self.unload_managed().await;
                    }
                }
                ActiveGpuLane::Other | ActiveGpuLane::None => {}
            }
            w.active_lane = target_lane;
        } else if w.active_lane == ActiveGpuLane::None {
            w.active_lane = target_lane;
        }

        // Atomically downgrade write lock to read guard — zero gap for racing writers!
        Ok(w.downgrade())
    }

    async fn ensure_ready_scoped(
        &self,
        cfg: &LocalEngineConfig,
        require_loopback: bool,
        pinned: bool,
    ) -> Result<(String, String)> {
        if require_loopback && !Self::is_loopback_endpoint(&cfg.endpoint) {
            return Err(anyhow!(
                "Modo --local-only bloqueou inferência: endpoint configurado (`{}`) não é loopback (127.0.0.1 / ::1 / localhost).",
                cfg.endpoint
            ));
        }
        let backends = self.probe_backends_filtered(cfg, require_loopback).await;
        let norm_ep = crate::config::EquinoxConfig::normalize_local_endpoint(&cfg.endpoint, &cfg.mode);
        let wants_ollama = LocalEngineConfig::is_ollama_endpoint(&norm_ep) && cfg.mode != "managed_llama_server";
        let wants_magnitude = LocalEngineConfig::is_magnitude_endpoint(&norm_ep);

        // M-04: Match exact configured endpoint first. When targeting Magnitude or `pinned`, NEVER silently
        // jump from a custom endpoint to `:10100` or another discovered server!
        let matched = backends
            .iter()
            .find(|b| b.online && b.endpoint.eq_ignore_ascii_case(&norm_ep))
            .or_else(|| {
                if !pinned && wants_ollama && norm_ep.eq_ignore_ascii_case("http://127.0.0.1:11434/v1") {
                    backends.iter().find(|b| b.name == "ollama" && b.online)
                } else {
                    None
                }
            });

        if let Some(b) = matched {
            let model = resolve_model_for_endpoint(&b.models, &cfg.model, &b.endpoint, pinned)?;
            let mut st = self.inner.write().await;
            st.last_used = Some(Instant::now());
            st.status = "ready".to_string();
            st.active_endpoint = b.endpoint.clone();
            st.active_model = model.clone();
            return Ok((b.endpoint.clone(), model));
        }

        // If user explicitly targeted Magnitude or `pinned`, fail cleanly without silently hijacking another endpoint!
        if wants_magnitude {
            return Err(anyhow!(
                "Magnitude ({norm_ep}) está offline. Inicie o daemon do Magnitude (`magnitude serve`) ou conclua esta fatia na faixa rápida / frontier."
            ));
        }
        if pinned {
            return Err(anyhow!(
                "Backend fixado ({norm_ep}) para o modelo `{}` está offline ou indisponível.",
                cfg.model
            ));
        }

        // If user selected Ollama (:11434), auto-start Ollama on demand instead of hijacking :11434 with llama-server!
        if wants_ollama {
            if self.try_start_ollama().await {
                let re_probed = self.probe_backends_filtered(cfg, require_loopback).await;
                if let Some(b) = re_probed
                    .iter()
                    .find(|b| b.online && b.endpoint.eq_ignore_ascii_case(&norm_ep))
                    .or_else(|| re_probed.iter().find(|b| b.name == "ollama" && b.online))
                {
                    let model = resolve_model_for_endpoint(&b.models, &cfg.model, &b.endpoint, false)?;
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
            let status = self.start_managed_scoped(cfg, require_loopback).await?;
            if status.status == "ready" {
                return Ok((status.active_endpoint, status.active_model));
            }
        }

        // Fallback to any discovered local OpenAI-compatible engine (Magnitude, LM Studio, llama-server, Ollama)
        if cfg.mode == "auto" {
            if let Some(b) = backends.into_iter().find(|b| b.online) {
                let model = resolve_model_for_endpoint(&b.models, &cfg.model, &b.endpoint, false)
                    .unwrap_or_else(|_| pick_preferred_model(&b.models, &cfg.model));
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
        self.chat_scoped(cfg, messages, tools, temperature, max_tokens, false, false)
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
        self.chat_scoped(cfg, messages, tools, temperature, max_tokens, true, false)
            .await
    }

    /// H-06 + M-09: Strictly loopback-only, pinned backend + pinned model inference for AutoResearch
    /// shootouts (zero credential carryover, zero transparent rerouting or model failover).
    pub async fn chat_pinned_local(
        &self,
        cfg: &LocalEngineConfig,
        messages: &[Value],
        tools: Option<&[Value]>,
        temperature: f32,
        max_tokens: u32,
    ) -> Result<ChatCompletion> {
        self.chat_scoped(cfg, messages, tools, temperature, max_tokens, true, true)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn chat_scoped(
        &self,
        cfg: &LocalEngineConfig,
        messages: &[Value],
        tools: Option<&[Value]>,
        temperature: f32,
        max_tokens: u32,
        require_loopback: bool,
        pinned: bool,
    ) -> Result<ChatCompletion> {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        let _in_flight_guard = InFlightGuard(self.in_flight.clone());
        let (endpoint, model) = self.ensure_ready_scoped(cfg, require_loopback, pinned).await?;
        if require_loopback && !Self::is_loopback_endpoint(&endpoint) {
            return Err(anyhow!(
                "Modo --local-only bloqueou inferência: endpoint resolvido (`{endpoint}`) não é loopback."
            ));
        }
        let managed_llama_active = self.inner.read().await.managed.is_some();
        let is_magnitude = LocalEngineConfig::is_magnitude_endpoint(&endpoint);
        let is_ollama = LocalEngineConfig::is_ollama_endpoint(&endpoint) && !managed_llama_active && !is_magnitude;
        let target_lane = if is_magnitude {
            ActiveGpuLane::Magnitude
        } else if is_ollama {
            ActiveGpuLane::Ollama
        } else if managed_llama_active || LocalEngineConfig::is_llama_server_endpoint(&endpoint) {
            ActiveGpuLane::ManagedLlama
        } else {
            ActiveGpuLane::Other
        };

        // H-04: Hold GPU residency guard across the ENTIRE inference turn so no competing backend
        // can evict weights mid-flight or reload immediately after eviction!
        let _residency_guard = self
            .acquire_gpu_residency_guard(cfg, target_lane, &model)
            .await?;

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

        let needs_fallback = if pinned {
            false
        } else {
            match &primary {
                Err(_) if is_ollama && !require_loopback => true,
                Ok(resp)
                    if is_ollama
                        && tools.map(|t| !t.is_empty()).unwrap_or(false)
                        && is_false_safety_refusal(&resp.content, resp.tool_calls.is_empty()) =>
                {
                    true
                }
                _ => false,
            }
        };

        if needs_fallback {
            let backends = self.probe_backends_filtered(cfg, require_loopback).await;
            let available: Vec<String> = backends
                .into_iter()
                .find(|b| b.online && LocalEngineConfig::is_ollama_endpoint(&b.endpoint))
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

        let is_loopback_dest = Self::is_loopback_endpoint(&url);
        if require_loopback && !is_loopback_dest {
            return Err(anyhow!(
                "Modo --local-only bloqueou destino não-loopback antes do envio (`{url}`)."
            ));
        }
        // H-01: ALWAYS use redirect-disabled, proxy-disabled `loopback_client` for local loopback calls!
        let http_client = if require_loopback || is_loopback_dest {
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
        if (require_loopback || is_loopback_dest) && status.is_redirection() {
            return Err(anyhow!(
                "Inferência local bloqueou redirecionamento HTTP ({status}) para proteger seu código."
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

/// P0 + M-02 Strict OpenAI `/models` JSON schema validator:
/// Requires a JSON object with a `"data"` array (<= 256 items) where EVERY entry is an object
/// containing a non-empty string `"id"` (<= 256 chars). Rejects HTML pages, plain text, empty `{}`
/// objects, or non-OpenAI payloads so unrelated local servers cannot spoof discovery!
pub fn parse_openai_models_response(bytes: &[u8]) -> Option<Vec<String>> {
    let body: Value = serde_json::from_slice(bytes).ok()?;
    let arr = body.as_object()?.get("data")?.as_array()?;
    if arr.len() > 256 {
        return None;
    }
    let mut models = Vec::with_capacity(arr.len());
    for item in arr {
        let id = item
            .as_object()?
            .get("id")?
            .as_str()?
            .trim();
        if id.is_empty() || id.len() > 256 {
            return None;
        }
        models.push(id.to_string());
    }
    Some(models)
}

/// Exact or implicit-`:latest` Ollama model name matcher for `/api/ps` residency and ownership checks.
pub fn ollama_model_matches(resident: &str, wanted: &str) -> bool {
    let r = resident.trim().to_ascii_lowercase();
    let w = wanted.trim().to_ascii_lowercase();
    if r.is_empty() || w.is_empty() {
        return false;
    }
    if r == w {
        return true;
    }
    if !w.contains(':') && r == format!("{w}:latest") {
        return true;
    }
    if !r.contains(':') && w == format!("{r}:latest") {
        return true;
    }
    false
}

/// M-04: Resolves the model ID to execute on `endpoint`, pinning explicit Magnitude and `pinned`
/// selections instead of silently substituting another model from `available`!
fn resolve_model_for_endpoint(
    available: &[String],
    configured: &str,
    endpoint: &str,
    pinned: bool,
) -> Result<String> {
    let want = configured.trim();
    let is_magnitude = LocalEngineConfig::is_magnitude_endpoint(endpoint);
    if is_magnitude || pinned {
        if !want.is_empty() {
            if let Some(exact) = available.iter().find(|m| m.eq_ignore_ascii_case(want)) {
                return Ok(exact.clone());
            }
            if !is_magnitude && !want.contains(':') {
                let latest = format!("{want}:latest");
                if let Some(m) = available.iter().find(|m| m.eq_ignore_ascii_case(&latest)) {
                    return Ok(m.clone());
                }
            }
            if is_magnitude && available.is_empty() {
                // Magnitude lazy-loads on demand when `/models` returns empty list.
                return Ok(want.to_string());
            }
            return Err(anyhow!(
                "Modelo `{want}` não encontrado em `{endpoint}` (disponíveis: {}). Selecione um modelo disponível ou verifique o backend.",
                if available.is_empty() {
                    "nenhum".to_string()
                } else {
                    available.join(", ")
                }
            ));
        }
    }
    Ok(pick_preferred_model(available, configured))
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
            loop {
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
        let ollama_evicted_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ollama_evicted_flag_c = ollama_evicted_flag.clone();
        let ollama_srv = tokio::spawn(async move {
            loop {
                if let Ok((mut sock, _)) = ollama_listener.accept().await {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first_line = req.lines().next().unwrap_or("").to_string();
                    let body = if first_line.starts_with("GET /api/ps") {
                        if ollama_evicted_flag_c.load(Ordering::SeqCst) {
                            r#"{"models":[]}"#
                        } else {
                            r#"{"models":[{"name":"granite4:tiny-h","size":4000000000,"size_vram":4000000000}]}"#
                        }
                    } else {
                        ollama_evictions_c.lock().unwrap().push(req.clone());
                        ollama_evicted_flag_c.store(true, Ordering::SeqCst);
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

        // H-07: Inject mock VRAM (16 GiB) + ephemeral mock Ollama base so tests NEVER contact production 127.0.0.1:11434!
        let mut mag_cfg = crate::config::EquinoxConfig::default().local_engine;
        mag_cfg.endpoint = format!("http://{}/inference/v1", mag_addr);
        mag_cfg.model = "qwen3-coder-30b-a3b".into();
        mag_cfg.mode = "external".into();
        let mag_mgr = LocalEngineManager::new_for_test(
            &mag_cfg,
            Some(16_384),
            Some(format!("http://{}", ollama_addr)),
        );
        // Mark `granite4:tiny-h` as Equinox-owned so residency transition evicts & verifies it cleanly!
        mag_mgr
            .residency_lock
            .write()
            .await
            .owned_ollama_models
            .insert("granite4:tiny-h".to_string());

        // Verify Magnitude `/inference/v1/models` discovery + `/inference/v1/chat/completions` + verified WDDM eviction!
        let msgs = vec![json!({"role": "user", "content": "ping"})];
        let completion = mag_mgr.chat_loopback_only(&mag_cfg, &msgs, None, 0.1, 32).await.unwrap();
        assert_eq!(completion.content, "Magnitude OK");
        assert_eq!(completion.model, "qwen3-coder-30b-a3b");
        {
            let evs = ollama_evictions.lock().unwrap();
            assert_eq!(evs.len(), 1, "H-04: Transitioning to Magnitude MUST evict owned Ollama model once!");
            assert!(evs[0].contains("granite4:tiny-h") && evs[0].contains("\"keep_alive\":0"));
        }
        // Second turn on Magnitude MUST NOT repeat eviction!
        let completion2 = mag_mgr.chat_loopback_only(&mag_cfg, &msgs, None, 0.1, 32).await.unwrap();
        assert_eq!(completion2.content, "Magnitude OK");
        assert_eq!(
            ollama_evictions.lock().unwrap().len(),
            1,
            "H-04: Repeated Magnitude turns MUST NOT repeat eviction!"
        );
        {
            let paths = mag_paths.lock().unwrap();
            assert!(paths.iter().any(|p| p.starts_with("GET /inference/v1/models")));
            assert!(paths.iter().any(|p| p.starts_with("POST /inference/v1/chat/completions")));
        }

        // M-04: Explicit missing Magnitude model ID MUST fail cleanly (NO silent fallback to listed 30B)!
        let mut missing_cfg = mag_cfg.clone();
        missing_cfg.model = "qwen3-next-80b-a3b".into();
        let err = mag_mgr
            .chat_loopback_only(&missing_cfg, &msgs, None, 0.1, 32)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("qwen3-next-80b-a3b") && err.contains("não encontrado"),
            "M-04: Missing Magnitude model MUST return explicit error, got: {err}"
        );

        mag_srv.abort();
        ollama_srv.abort();
    }

    #[tokio::test]
    async fn gpu_residency_coordinator_serializes_concurrent_ollama_and_magnitude_and_protects_external_models() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1) Prove an in-flight Ollama request finishes BEFORE Magnitude evicts it (`H-04`)!
        let timeline: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));

        let ollama_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ollama_addr = ollama_listener.local_addr().unwrap();
        let tl_ollama = timeline.clone();
        let evicted_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let evicted_flag_c = evicted_flag.clone();
        let ollama_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = ollama_listener.accept().await else {
                    break;
                };
                let tl = tl_ollama.clone();
                let ev_f = evicted_flag_c.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first = req.lines().next().unwrap_or("");
                    let body = if first.starts_with("GET /v1/models") {
                        r#"{"object":"list","data":[{"id":"granite4:tiny-h"}]}"#
                    } else if first.starts_with("POST /v1/chat/completions") || first.starts_with("POST /api/chat") {
                        tl.lock().unwrap().push("ollama_start");
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        tl.lock().unwrap().push("ollama_end");
                        r#"{"message":{"role":"assistant","content":"ollama ok"},"prompt_eval_count":5,"eval_count":3}"#
                    } else if first.starts_with("GET /api/ps") {
                        if ev_f.load(Ordering::SeqCst) {
                            r#"{"models":[]}"#
                        } else {
                            r#"{"models":[{"name":"granite4:tiny-h"}]}"#
                        }
                    } else {
                        tl.lock().unwrap().push("ollama_evict");
                        ev_f.store(true, Ordering::SeqCst);
                        r#"{"done":true}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let mag_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mag_addr = mag_listener.local_addr().unwrap();
        let tl_mag = timeline.clone();
        let mag_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = mag_listener.accept().await else {
                    break;
                };
                let tl = tl_mag.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first = req.lines().next().unwrap_or("");
                    let body = if first.starts_with("GET /inference/v1/models") {
                        r#"{"object":"list","data":[{"id":"qwen3-coder-30b-a3b"}]}"#
                    } else {
                        tl.lock().unwrap().push("mag_start");
                        r#"{"choices":[{"message":{"role":"assistant","content":"mag ok"}}],"usage":{"prompt_tokens":5,"completion_tokens":3}}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let mut fast_cfg = crate::config::EquinoxConfig::default().local_engine;
        fast_cfg.endpoint = format!("http://{}/v1", ollama_addr);
        fast_cfg.model = "granite4:tiny-h".into();
        fast_cfg.mode = "external".into();

        let mut mag_cfg = fast_cfg.clone();
        mag_cfg.endpoint = format!("http://{}/inference/v1", mag_addr);
        mag_cfg.model = "qwen3-coder-30b-a3b".into();

        // Force `fast_cfg` to be treated as Ollama lane by seeding residency as Ollama + owned model!
        let mgr = LocalEngineManager::new_for_test(
            &fast_cfg,
            Some(16_384),
            Some(format!("http://{}", ollama_addr)),
        );
        {
            let mut w = mgr.residency_lock.write().await;
            w.active_lane = ActiveGpuLane::Ollama;
            w.owned_ollama_models.insert("granite4:tiny-h".to_string());
        }

        // Hold an Ollama read guard simulating an active compression/shadow request for 120ms,
        // while a concurrent Magnitude request tries to transition and evict!
        let mgr_read = mgr.clone();
        let tl_read = timeline.clone();
        let h_fast = tokio::spawn(async move {
            let _guard = mgr_read
                .acquire_gpu_residency_guard(&fast_cfg, ActiveGpuLane::Ollama, "granite4:tiny-h")
                .await
                .unwrap();
            tl_read.lock().unwrap().push("ollama_start");
            tokio::time::sleep(Duration::from_millis(120)).await;
            tl_read.lock().unwrap().push("ollama_end");
        });

        tokio::time::sleep(Duration::from_millis(25)).await;
        let msgs = vec![json!({"role": "user", "content": "code"})];
        let res = mgr.chat_pinned_local(&mag_cfg, &msgs, None, 0.1, 32).await.unwrap();
        assert_eq!(res.content, "mag ok");
        h_fast.await.unwrap();

        let seq = timeline.lock().unwrap().clone();
        let pos_end = seq.iter().position(|&e| e == "ollama_end").unwrap();
        let pos_evict = seq.iter().position(|&e| e == "ollama_evict").unwrap();
        let pos_mag = seq.iter().position(|&e| e == "mag_start").unwrap();
        assert!(
            pos_end < pos_evict && pos_evict < pos_mag,
            "H-04: In-flight Ollama MUST finish before eviction and Magnitude start! seq={seq:?}"
        );

        // 2) Prove externally owned Ollama model is NOT silently killed and blocks Magnitude cleanly!
        let ext_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ext_addr = ext_listener.local_addr().unwrap();
        let ext_srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = ext_listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"models":[{"name":"foreign-app-model:70b"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let ext_mgr = LocalEngineManager::new_for_test(
            &mag_cfg,
            Some(16_384),
            Some(format!("http://{}", ext_addr)),
        );
        let err = ext_mgr
            .chat_pinned_local(&mag_cfg, &msgs, None, 0.1, 32)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("foreign-app-model:70b"),
            "H-04: External Ollama model MUST block Magnitude cleanly instead of being killed! got: {err}"
        );

        ollama_srv.abort();
        mag_srv.abort();
        ext_srv.abort();
    }

    #[tokio::test]
    async fn oversized_models_response_is_rejected_while_streaming() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                // Declare >2 MiB Content-Length so bounded reader aborts immediately without buffering!
                let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 5242880\r\n\r\n";
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let mut cfg = crate::config::EquinoxConfig::default().local_engine;
        cfg.endpoint = format!("http://{}/v1", addr);
        cfg.mode = "external".into();
        let mgr = LocalEngineManager::new(&cfg);
        let backends = mgr.probe_backends_loopback(&cfg).await;
        let hit = backends.iter().find(|b| b.name == "configured").unwrap();
        assert!(!hit.online, "M-02: Oversized `/models` response MUST be rejected!");
        srv.abort();
    }

    #[tokio::test]
    async fn local_only_managed_start_blocks_non_loopback_endpoint() {
        let mut cfg = crate::config::EquinoxConfig::default().local_engine;
        cfg.endpoint = "https://remote.example.com/v1".into();
        cfg.mode = "managed_llama_server".into();
        cfg.model_path = Some("dummy.gguf".into());
        let mgr = LocalEngineManager::new(&cfg);
        let err = mgr
            .start_managed_scoped(&cfg, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("loopback") || err.contains("--local-only"),
            "M-05: Local-only managed start MUST reject remote endpoint, got: {err}"
        );
    }
}
