use crate::catalog::{
    BenchmarkScore, CatalogResponse, HfDiscoveredGem, LiveModelIntel, LocalPerfStats,
    compute_vram_fit,
};
use crate::config::EquinoxConfig;
use crate::db::Db;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const CACHE_TTL_SECS: u64 = 6 * 3600;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CachedIntelBundle {
    pub updated_at: String,
    pub sources: Vec<String>,
    pub aider_scores: HashMap<String, f32>,
    pub evalplus_scores: HashMap<String, (f32, f32)>,
    pub hf_stats: HashMap<String, HfRepoStats>,
    pub aa_scores: HashMap<String, AaModelScore>,
    pub hf_raw_gems: Vec<RawHfGem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HfRepoStats {
    pub likes: u64,
    pub downloads: u64,
    pub trending_score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AaModelScore {
    pub intelligence_index: Option<f32>,
    pub coding_index: Option<f32>,
    pub speed_tps: Option<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawHfGem {
    pub repo_id: String,
    pub architecture: String,
    pub params_b: f32,
    pub est_q4_gb: f32,
    pub context_k: u32,
    pub likes: u64,
    pub downloads: u64,
    pub trending_score: f64,
    pub is_ternary: bool,
    pub is_coding: bool,
    pub is_reasoning: bool,
}

fn mem_cache() -> &'static Mutex<Option<(Instant, CachedIntelBundle)>> {
    static CACHE: OnceLock<Mutex<Option<(Instant, CachedIntelBundle)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn disk_cache_path() -> PathBuf {
    EquinoxConfig::home_dir().join("model_intel_cache.json")
}

pub fn invalidate_intel_cache() {
    if let Ok(mut g) = mem_cache().lock() {
        *g = None;
    }
    let _ = std::fs::remove_file(disk_cache_path());
}

fn load_disk_cache() -> Option<CachedIntelBundle> {
    let path = disk_cache_path();
    let meta = std::fs::metadata(&path).ok()?;
    let modified = meta.modified().ok()?;
    if modified.elapsed().ok()? > Duration::from_secs(CACHE_TTL_SECS) {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    serde_json::from_str::<CachedIntelBundle>(&text).ok()
}

fn save_disk_cache(bundle: &CachedIntelBundle) {
    let path = disk_cache_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string_pretty(bundle) {
        let _ = std::fs::write(path, text);
    }
}

fn normalize_key(raw: &str) -> String {
    raw.to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

fn is_spam_or_non_text_repo(repo_id: &str, arch: &str, tags: &[String]) -> bool {
    let id_l = repo_id.to_ascii_lowercase();
    let arch_l = arch.to_ascii_lowercase();
    let blocked_words = [
        "uncensored",
        "abliterated",
        "heretic",
        "nsfw",
        "erotica",
        "roleplay",
        "rp-",
        "-rp",
        "horni",
        "waifu",
        "image",
        "flux",
        "sdxl",
        "diffusion",
        "whisper",
        "tts",
        "audio",
        "video",
        "clip",
        "embed",
        "rerank",
        "ocr",
        "vl-2b-ocr",
        "imatrix-only",
    ];
    if blocked_words.iter().any(|w| id_l.contains(w) || arch_l.contains(w)) {
        return true;
    }
    for t in tags {
        let tl = t.to_ascii_lowercase();
        if matches!(
            tl.as_str(),
            "text-to-image"
                | "image-to-image"
                | "automatic-speech-recognition"
                | "text-to-speech"
                | "feature-extraction"
                | "sentence-similarity"
        ) {
            return true;
        }
    }
    false
}

fn parse_hf_model_to_raw_gem(item: &Value) -> Option<RawHfGem> {
    let repo_id = item.get("id").and_then(|v| v.as_str())?.to_string();
    let likes = item.get("likes").and_then(|v| v.as_u64()).unwrap_or(0);
    let downloads = item.get("downloads").and_then(|v| v.as_u64()).unwrap_or(0);
    let trending_score = item
        .get("trendingScore")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let tags: Vec<String> = item
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|t| t.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    let gguf = item.get("gguf");
    let arch = gguf
        .and_then(|g| g.get("architecture"))
        .and_then(|v| v.as_str())
        .unwrap_or("gguf")
        .to_string();

    if is_spam_or_non_text_repo(&repo_id, &arch, &tags) {
        return None;
    }

    let total_params = gguf
        .and_then(|g| g.get("total"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let params_b = if total_params >= 500_000_000 {
        (total_params as f32) / 1_000_000_000.0
    } else {
        // Fallback: parse e.g. "-14B-" or "-9B-" from repo_id
        extract_params_b_from_name(&repo_id)?
    };
    if !(2.0..=85.0).contains(&params_b) {
        return None;
    }

    let id_l = repo_id.to_ascii_lowercase();
    let is_ternary = id_l.contains("ternary")
        || id_l.contains("bitnet")
        || id_l.contains("1.58")
        || id_l.contains("bonsai");
    let est_q4_gb = if is_ternary {
        ((params_b * 0.28).max(1.5) * 10.0).round() / 10.0
    } else {
        ((params_b * 0.61).max(1.8) * 10.0).round() / 10.0
    };

    let ctx_raw = gguf
        .and_then(|g| g.get("context_length"))
        .and_then(|v| v.as_u64())
        .unwrap_or(32768);
    let context_k = ((ctx_raw as f64 / 1024.0).round() as u32).clamp(4, 1024);

    let is_coding = id_l.contains("cod")
        || id_l.contains("devstral")
        || id_l.contains("swe")
        || id_l.contains("fable")
        || tags.iter().any(|t| t.eq_ignore_ascii_case("code"));
    let is_reasoning = id_l.contains("reason")
        || id_l.contains("think")
        || id_l.contains("r1")
        || id_l.contains("cogito")
        || id_l.contains("qwq")
        || id_l.contains("mimo");

    Some(RawHfGem {
        repo_id,
        architecture: arch,
        params_b: (params_b * 10.0).round() / 10.0,
        est_q4_gb,
        context_k,
        likes,
        downloads,
        trending_score,
        is_ternary,
        is_coding,
        is_reasoning,
    })
}

fn extract_params_b_from_name(name: &str) -> Option<f32> {
    let upper = name.to_ascii_uppercase();
    let bytes = upper.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'B'
            && i > 0
            && (bytes[i - 1].is_ascii_digit())
            && (i + 1 == bytes.len() || !bytes[i + 1].is_ascii_alphabetic())
        {
            let mut start = i - 1;
            while start > 0 && (bytes[start - 1].is_ascii_digit() || bytes[start - 1] == b'.') {
                start -= 1;
            }
            if let Ok(v) = upper[start..i].parse::<f32>() {
                if (1.0..=120.0).contains(&v) {
                    return Some(v);
                }
            }
        }
    }
    None
}

/// Parses Aider's public `polyglot_leaderboard.yml` (45 KB) cleanly without external YAML crates.
pub fn parse_aider_polyglot_yaml(text: &str) -> HashMap<String, f32> {
    let mut out = HashMap::new();
    let mut cur_model: Option<String> = None;
    let mut cur_rate: Option<f32> = None;

    let flush = |model: &mut Option<String>, rate: &mut Option<f32>, map: &mut HashMap<String, f32>| {
        if let (Some(m), Some(r)) = (model.take(), rate.take()) {
            let k = normalize_key(&m);
            if !k.is_empty() && r > 0.0 {
                let entry = map.entry(k).or_insert(0.0);
                if r > *entry {
                    *entry = r;
                }
            }
        }
    };

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("- dirname:") {
            flush(&mut cur_model, &mut cur_rate, &mut out);
        } else if let Some(rest) = trimmed.strip_prefix("model:") {
            cur_model = Some(rest.trim().trim_matches('"').trim_matches('\'').to_string());
        } else if let Some(rest) = trimmed.strip_prefix("pass_rate_2:") {
            if let Ok(v) = rest.trim().parse::<f32>() {
                cur_rate = Some(v);
            }
        }
    }
    flush(&mut cur_model, &mut cur_rate, &mut out);
    out
}

/// Parses EvalPlus `results.json` (34 KB) -> `(humaneval+, mbpp+)`.
pub fn parse_evalplus_json(val: &Value) -> HashMap<String, (f32, f32)> {
    let mut out = HashMap::new();
    let Some(obj) = val.as_object() else {
        return out;
    };
    for (name, data) in obj {
        let Some(pass1) = data.get("pass@1") else {
            continue;
        };
        let he = pass1
            .get("humaneval+")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0) as f32;
        let mbpp = pass1.get("mbpp+").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
        if he > 0.0 || mbpp > 0.0 {
            out.insert(normalize_key(name), (he, mbpp));
        }
    }
    out
}

async fn fetch_live_intel_bundle(aa_api_key: Option<&str>) -> CachedIntelBundle {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(7))
        .user_agent("Equinox-AI-Hub/5.2")
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    // Fetch all zero-key sources in parallel!
    let hf_coder_fut = client
        .get("https://huggingface.co/api/models?search=coder&filter=gguf&sort=likes&direction=-1&limit=18&expand[]=gguf&expand[]=downloads&expand[]=likes&expand[]=trendingScore&expand[]=tags")
        .send();
    let hf_trend_fut = client
        .get("https://huggingface.co/api/models?filter=gguf&sort=trendingScore&direction=-1&limit=20&expand[]=gguf&expand[]=downloads&expand[]=likes&expand[]=trendingScore&expand[]=tags")
        .send();
    let hf_reason_fut = client
        .get("https://huggingface.co/api/models?search=reasoning&filter=gguf&sort=likes&direction=-1&limit=14&expand[]=gguf&expand[]=downloads&expand[]=likes&expand[]=trendingScore&expand[]=tags")
        .send();
    let evalplus_fut = client.get("https://evalplus.github.io/results.json").send();
    let aider_fut = client
        .get("https://raw.githubusercontent.com/Aider-AI/aider/main/aider/website/_data/polyglot_leaderboard.yml")
        .send();

    let (hf_coder_res, hf_trend_res, hf_reason_res, evalplus_res, aider_res) = tokio::join!(
        hf_coder_fut,
        hf_trend_fut,
        hf_reason_fut,
        evalplus_fut,
        aider_fut
    );

    let mut bundle = CachedIntelBundle {
        updated_at: Utc::now().to_rfc3339(),
        ..Default::default()
    };

    // 1. Hugging Face Hub GGUF discoveries & repo stats
    let mut seen_repos: HashSet<String> = HashSet::new();
    let mut hf_ok = false;
    for res in [hf_coder_res, hf_trend_res, hf_reason_res] {
        if let Ok(resp) = res {
            if resp.status().is_success() {
                if let Ok(arr) = resp.json::<Vec<Value>>().await {
                    hf_ok = true;
                    for item in &arr {
                        if let Some(id) = item.get("id").and_then(|v| v.as_str()) {
                            let likes = item.get("likes").and_then(|v| v.as_u64()).unwrap_or(0);
                            let downloads =
                                item.get("downloads").and_then(|v| v.as_u64()).unwrap_or(0);
                            let trending_score = item
                                .get("trendingScore")
                                .and_then(|v| v.as_f64())
                                .unwrap_or(0.0);
                            bundle.hf_stats.insert(
                                normalize_key(id),
                                HfRepoStats {
                                    likes,
                                    downloads,
                                    trending_score,
                                },
                            );
                        }
                        if let Some(gem) = parse_hf_model_to_raw_gem(item) {
                            if seen_repos.insert(gem.repo_id.clone()) {
                                bundle.hf_raw_gems.push(gem);
                            }
                        }
                    }
                }
            }
        }
    }
    if hf_ok {
        bundle.sources.push("Hugging Face Hub".into());
    }

    // 2. EvalPlus official leaderboard (34 KB JSON)
    if let Ok(resp) = evalplus_res {
        if resp.status().is_success() {
            if let Ok(val) = resp.json::<Value>().await {
                let parsed = parse_evalplus_json(&val);
                if !parsed.is_empty() {
                    bundle.evalplus_scores = parsed;
                    bundle.sources.push("EvalPlus".into());
                }
            }
        }
    }

    // 3. Aider Polyglot official leaderboard (45 KB YAML)
    if let Ok(resp) = aider_res {
        if resp.status().is_success() {
            if let Ok(txt) = resp.text().await {
                let parsed = parse_aider_polyglot_yaml(&txt);
                if !parsed.is_empty() {
                    bundle.aider_scores = parsed;
                    bundle.sources.push("Aider Polyglot".into());
                }
            }
        }
    }

    // 4. Optional Artificial Analysis / LLM Insights API v2 (free API key!)
    if let Some(key) = aa_api_key.map(str::trim).filter(|k| !k.is_empty()) {
        if let Ok(resp) = client
            .get("https://artificialanalysis.ai/api/v2/data/llms/models")
            .header("x-api-key", key)
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(val) = resp.json::<Value>().await {
                    if let Some(arr) = val.get("data").and_then(|d| d.as_array()) {
                        for m in arr {
                            let name = m
                                .get("name")
                                .and_then(|v| v.as_str())
                                .or_else(|| m.get("slug").and_then(|v| v.as_str()))
                                .unwrap_or("");
                            if name.is_empty() {
                                continue;
                            }
                            let evals = m.get("evaluations");
                            let intel = evals
                                .and_then(|e| e.get("artificial_analysis_intelligence_index"))
                                .and_then(|v| v.as_f64())
                                .map(|v| v as f32);
                            let coding = evals
                                .and_then(|e| e.get("artificial_analysis_coding_index"))
                                .and_then(|v| v.as_f64())
                                .map(|v| v as f32);
                            let tps = m
                                .get("median_output_tokens_per_second")
                                .and_then(|v| v.as_f64())
                                .map(|v| v as f32);
                            if intel.is_some() || coding.is_some() {
                                bundle.aa_scores.insert(
                                    normalize_key(name),
                                    AaModelScore {
                                        intelligence_index: intel,
                                        coding_index: coding,
                                        speed_tps: tps,
                                    },
                                );
                            }
                        }
                        if !bundle.aa_scores.is_empty() {
                            bundle.sources.push("Artificial Analysis".into());
                        }
                    }
                }
            }
        }
    }

    bundle
}

pub async fn get_or_refresh_intel_bundle(
    aa_api_key: Option<&str>,
    force_refresh: bool,
) -> CachedIntelBundle {
    if !force_refresh {
        if let Ok(g) = mem_cache().lock() {
            if let Some((ts, ref bundle)) = *g {
                if ts.elapsed() < Duration::from_secs(CACHE_TTL_SECS) {
                    return bundle.clone();
                }
            }
        }
        if let Some(disk) = load_disk_cache() {
            if let Ok(mut g) = mem_cache().lock() {
                *g = Some((Instant::now(), disk.clone()));
            }
            return disk;
        }
    }

    let fresh = fetch_live_intel_bundle(aa_api_key).await;
    if !fresh.sources.is_empty() {
        save_disk_cache(&fresh);
    }
    if let Ok(mut g) = mem_cache().lock() {
        *g = Some((Instant::now(), fresh.clone()));
    }
    fresh
}

fn score_raw_gem_for_hardware(
    raw: &RawHfGem,
    effective_vram_gb: f32,
    usable_vram_gb: f32,
    ram_gb: f32,
    installed_ollama: &[String],
    active_ollama_models: &[String],
) -> HfDiscoveredGem {
    let kv_gb = if raw.architecture.to_ascii_lowercase().contains("mamba")
        || raw.architecture.to_ascii_lowercase().contains("granite")
    {
        0.8
    } else if raw.params_b <= 10.0 {
        1.5
    } else if raw.params_b <= 18.0 {
        2.1
    } else {
        2.6
    };
    let (fit, fit_label, _, _, _, _, _) = compute_vram_fit(
        effective_vram_gb,
        usable_vram_gb,
        ram_gb,
        raw.est_q4_gb,
        kv_gb,
        raw.est_q4_gb * 0.85,
    );

    // Gem Score rewards community love-per-download ("under-hyped gems"), real coding/reasoning focus & hardware fit!
    let love_ratio = (raw.likes as f64) / ((raw.downloads.max(500) as f64).powf(0.55));
    let love_pts = (love_ratio * 2.4).min(38.0);
    let trend_pts = (raw.trending_score.max(0.0).ln_1p() * 5.5).min(18.0);
    let focus_pts = (if raw.is_coding { 16.0 } else { 0.0 })
        + (if raw.is_reasoning { 10.0 } else { 0.0 })
        + (if raw.is_ternary { 10.0 } else { 0.0 })
        + (if raw.context_k >= 128 { 8.0 } else { 3.0 });
    let fit_pts = match fit.as_str() {
        "ideal" => 24.0,
        "good" => 16.0,
        "tight" => 6.0,
        _ => -24.0,
    };
    let gem_score = (love_pts + trend_pts + focus_pts + fit_pts).clamp(15.0, 99.0) as u8;

    let ollama_pull_ref = format!("hf.co/{}", raw.repo_id);
    // C15-M06: Expose exact resolved unambiguous Ollama tag for HF Radar activation!
    let installed_tag = crate::catalog::resolve_catalog_installed_ollama_tag(installed_ollama, &ollama_pull_ref);
    let installed = installed_tag.is_some()
        || installed_ollama.iter().any(|m| {
            m.eq_ignore_ascii_case(&ollama_pull_ref)
                || m.to_ascii_lowercase()
                    .starts_with(&format!("{}:", ollama_pull_ref.to_ascii_lowercase()))
        });
    // N-M01: Match against ALL backend-qualified active Ollama models (never non-Ollama backends!).
    let active = active_ollama_models.iter().any(|am| {
        am.eq_ignore_ascii_case(&ollama_pull_ref)
            || am
                .to_ascii_lowercase()
                .starts_with(&format!("{}:", ollama_pull_ref.to_ascii_lowercase()))
    });

    let display_name = raw
        .repo_id
        .split('/')
        .nth(1)
        .unwrap_or(&raw.repo_id)
        .trim_end_matches("-GGUF")
        .trim_end_matches("-gguf")
        .replace('-', " ");

    let why_gem_pt = if raw.is_ternary {
        format!(
            "Quantização 1.58-bit Ternária (~{:.1} GB para {:.0}B params) · {} likes no HF · contexto {}K.",
            raw.est_q4_gb, raw.params_b, raw.likes, raw.context_k
        )
    } else if raw.is_coding {
        format!(
            "Fine-tune/GGUF focado em código ({:.0}B · ~{:.1} GB) · {} likes no HF · contexto {}K.",
            raw.params_b, raw.est_q4_gb, raw.likes, raw.context_k
        )
    } else if raw.is_reasoning {
        format!(
            "Modelo comunitário de raciocínio ({:.0}B · ~{:.1} GB) · {} likes · {}K contexto.",
            raw.params_b, raw.est_q4_gb, raw.likes, raw.context_k
        )
    } else {
        format!(
            "Alta aprovação na comunidade HF ({} likes · {:.0}B · ~{:.1} GB · {}K contexto).",
            raw.likes, raw.params_b, raw.est_q4_gb, raw.context_k
        )
    };

    HfDiscoveredGem {
        repo_id: raw.repo_id.clone(),
        ollama_pull_ref,
        display_name,
        architecture: raw.architecture.clone(),
        params_b: raw.params_b,
        est_q4_gb: raw.est_q4_gb,
        context_k: raw.context_k,
        likes: raw.likes,
        downloads: raw.downloads,
        trending_score: (raw.trending_score * 10.0).round() / 10.0,
        gem_score,
        fit,
        fit_label,
        why_gem_pt,
        already_installed: installed,
        installed_tag,
        active,
        target_endpoint: None,
    }
}

/// Live on-demand Hugging Face GGUF search right inside Equinox!
pub async fn search_hf_gguf(
    query: &str,
    effective_vram_gb: f32,
    usable_vram_gb: f32,
    ram_gb: f32,
    installed_ollama: &[String],
    active_ollama_models: &[String],
) -> Vec<HfDiscoveredGem> {
    let q = query.trim();
    if q.is_empty() {
        return Vec::new();
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(7))
        .user_agent("Equinox-AI-Hub/5.2")
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    let url = format!(
        "https://huggingface.co/api/models?search={}&filter=gguf&sort=likes&direction=-1&limit=16&expand[]=gguf&expand[]=downloads&expand[]=likes&expand[]=trendingScore&expand[]=tags",
        urlencoding_minimal(q)
    );
    let Ok(resp) = client.get(&url).send().await else {
        return Vec::new();
    };
    if !resp.status().is_success() {
        return Vec::new();
    }
    let Ok(arr) = resp.json::<Vec<Value>>().await else {
        return Vec::new();
    };

    let mut gems: Vec<HfDiscoveredGem> = arr
        .iter()
        .filter_map(parse_hf_model_to_raw_gem)
        .map(|raw| {
            score_raw_gem_for_hardware(
                &raw,
                effective_vram_gb,
                usable_vram_gb,
                ram_gb,
                installed_ollama,
                active_ollama_models,
            )
        })
        .collect();
    gems.sort_by(|a, b| b.gem_score.cmp(&a.gem_score).then_with(|| b.likes.cmp(&a.likes)));
    gems.truncate(12);
    gems
}

fn urlencoding_minimal(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if b == b' ' {
            out.push_str("%20");
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn compute_local_perf_by_model(db: &Db) -> HashMap<String, LocalPerfStats> {
    let mut out: HashMap<String, LocalPerfStats> = HashMap::new();
    let Ok(wos) = db.list_work_orders(400) else {
        return out;
    };
    struct Acc {
        total: u64,
        succeeded: u64,
        q_sum: f64,
        dur_sum: f64,
    }
    let mut map: HashMap<String, Acc> = HashMap::new();
    for wo in wos {
        if wo.assigned_engine != "local" || wo.local_model.trim().is_empty() {
            continue;
        }
        if !matches!(wo.status.as_str(), "succeeded" | "applied" | "failed") {
            continue;
        }
        let key = normalize_key(&wo.local_model);
        let acc = map.entry(key).or_insert(Acc {
            total: 0,
            succeeded: 0,
            q_sum: 0.0,
            dur_sum: 0.0,
        });
        acc.total += 1;
        if wo.status == "succeeded" || wo.status == "applied" {
            acc.succeeded += 1;
        }
        acc.q_sum += wo.quality_score as f64;
        acc.dur_sum += (wo.duration_ms as f64) / 1000.0;
    }

    for (k, a) in map {
        if a.total == 0 {
            continue;
        }
        out.insert(
            k,
            LocalPerfStats {
                tasks_run: a.total,
                avg_quality: ((a.q_sum / a.total as f64) * 10.0).round() as f32 / 10.0,
                avg_duration_secs: ((a.dur_sum / a.total as f64) * 10.0).round() as f32 / 10.0,
                success_rate_pct: (((a.succeeded as f64 / a.total as f64) * 100.0) * 10.0).round()
                    as f32
                    / 10.0,
            },
        );
    }
    out
}

fn fuzzy_find_score<T: Clone>(map: &HashMap<String, T>, candidates: &[String]) -> Option<T> {
    for cand in candidates {
        let k = normalize_key(cand);
        if k.len() < 4 {
            continue;
        }
        if let Some(v) = map.get(&k) {
            return Some(v.clone());
        }
        if let Some((_, v)) = map
            .iter()
            .find(|(mk, _)| mk.contains(&k) || (mk.len() >= 6 && k.contains(mk.as_str())))
        {
            return Some(v.clone());
        }
    }
    None
}

/// Enriches a hardware-scored `CatalogResponse` with LIVE Aider Polyglot, EvalPlus,
/// Hugging Face Hub, Artificial Analysis (optional key), and Equinox's real local telemetry!
pub async fn enrich_catalog_response(
    db: &Db,
    cfg: &EquinoxConfig,
    mut resp: CatalogResponse,
    installed_ollama: &[String],
    active_ollama_models: &[String],
    force_refresh: bool,
) -> CatalogResponse {
    let aa_key = cfg
        .model_intel
        .artificial_analysis_api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    resp.aa_key_configured = aa_key.is_some();

    let bundle = get_or_refresh_intel_bundle(aa_key, force_refresh).await;
    let local_perf_map = compute_local_perf_by_model(db);
    let hw = crate::config::detect_hardware();
    let profile = crate::profile_advisor::resolve_user_profile(db, cfg, &hw);

    let mut sources = bundle.sources.clone();
    if profile.arena_tested_count > 0 {
        sources.push("Sua Arena".into());
    }
    if !local_perf_map.is_empty() {
        sources.push("Sua GPU Real".into());
    }
    if sources.is_empty() {
        sources.push("Catálogo Verificado".into());
    }
    resp.active_sources = sources;
    if !bundle.updated_at.is_empty() {
        resp.intel_updated_at = Some(bundle.updated_at.clone());
    }

    for m in &mut resp.models {
        let mut cands = vec![m.source_ref.clone(), m.id.clone(), m.name.clone()];
        if let Some(ref repo) = m.hf_repo {
            cands.push(repo.clone());
            if let Some(short) = repo.split('/').nth(1) {
                cands.push(short.to_string());
            }
        }

        // Attach Equinox REAL local telemetry on THIS user's machine!
        if let Some(lp) = fuzzy_find_score(&local_perf_map, &cands) {
            m.local_perf = Some(lp);
        }

        let mut intel = LiveModelIntel::default();

        if let Some(hf) = fuzzy_find_score(&bundle.hf_stats, &cands) {
            intel.hf_likes = Some(hf.likes);
            intel.hf_downloads = Some(hf.downloads);
            intel.hf_trending = Some(hf.trending_score);
            intel.sources.push("Hugging Face".into());
        }

        if let Some(aider) = fuzzy_find_score(&bundle.aider_scores, &cands) {
            intel.aider_polyglot_pct = Some(aider);
            intel.sources.push("Aider Polyglot".into());
            if !m.benchmarks.iter().any(|b| b.benchmark.contains("Aider")) {
                m.benchmarks.push(BenchmarkScore {
                    label: "Edição Multi-arq".into(),
                    benchmark: "Aider Polyglot".into(),
                    score: aider.clamp(0.0, 100.0),
                    display: format!("{aider:.1}%"),
                    source: "Aider ao vivo".into(),
                });
            }
        }

        if let Some((he, mbpp)) = fuzzy_find_score(&bundle.evalplus_scores, &cands) {
            intel.evalplus_humaneval_pct = Some(he);
            intel.evalplus_mbpp_pct = Some(mbpp);
            intel.sources.push("EvalPlus".into());
            if he > 0.0 && !m.benchmarks.iter().any(|b| b.benchmark.contains("HumanEval+")) {
                m.benchmarks.push(BenchmarkScore {
                    label: "Código".into(),
                    benchmark: "EvalPlus HumanEval+".into(),
                    score: he.clamp(0.0, 100.0),
                    display: format!("{he:.1}%"),
                    source: "EvalPlus ao vivo".into(),
                });
            }
        }

        if let Some(aa) = fuzzy_find_score(&bundle.aa_scores, &cands) {
            intel.aa_intelligence_index = aa.intelligence_index;
            intel.aa_coding_index = aa.coding_index;
            intel.aa_speed_tps = aa.speed_tps;
            intel.sources.push("Artificial Analysis".into());
            if let Some(ci) = aa.coding_index {
                m.benchmarks.push(BenchmarkScore {
                    label: "Índice Código".into(),
                    benchmark: "Artificial Analysis".into(),
                    score: ci.clamp(0.0, 100.0),
                    display: format!("{ci:.0}"),
                    source: "AA ao vivo".into(),
                });
            }
        }

        if !intel.sources.is_empty() {
            m.live_intel = Some(intel);
        }
    }

    // Rank live Hugging Face discovered hidden gems tailored to THIS user's GPU VRAM!
    let mut gems: Vec<HfDiscoveredGem> = bundle
        .hf_raw_gems
        .iter()
        .map(|raw| {
            score_raw_gem_for_hardware(
                raw,
                resp.effective_vram_gb,
                resp.usable_vram_gb,
                resp.ram_gb,
                installed_ollama,
                active_ollama_models,
            )
        })
        .collect();
    gems.sort_by(|a, b| {
        let a_fits = a.fit != "too_heavy";
        let b_fits = b.fit != "too_heavy";
        b_fits
            .cmp(&a_fits)
            .then_with(|| b.gem_score.cmp(&a.gem_score))
            .then_with(|| b.likes.cmp(&a.likes))
    });
    gems.truncate(12);
    crate::profile_advisor::apply_profile_to_models(&mut resp.models, &profile, &resp.use_case);
    crate::profile_advisor::apply_profile_to_hf_gems(&mut gems, &profile);
    resp.hf_gems = gems;

    let best_local = resp
        .models
        .iter()
        .find(|m| m.recommended)
        .or_else(|| resp.models.iter().find(|m| m.fit == "ideal" || m.fit == "good"));
    let local_duo = crate::profile_advisor::build_local_duo(&resp.models, &profile);
    let ai_squad = crate::profile_advisor::build_ai_squad(&profile, best_local);
    let (headline_pt, detail_pt, next_tip_pt) =
        crate::profile_advisor::build_advisor_copy(&profile, &resp.models, resp.usable_vram_gb);

    resp.advisor_headline_pt = headline_pt;
    resp.advisor_detail_pt = detail_pt;
    resp.next_tip_pt = Some(next_tip_pt);
    resp.local_duo = local_duo;
    resp.ai_squad = ai_squad;
    resp.profile = Some(profile);

    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_aider_yaml_evalplus_json_and_filters_hf_spam() {
        let sample_yaml = r#"
- dirname: 2025-05-01-devstral
  model: Devstral Small 2
  pass_rate_1: 31.0
  pass_rate_2: 52.4
- dirname: 2025-05-02-qwen
  model: Qwen 2.5 Coder 14B
  pass_rate_2: 41.8
"#;
        let aider = parse_aider_polyglot_yaml(sample_yaml);
        assert_eq!(aider.get("devstralsmall2"), Some(&52.4));
        assert_eq!(aider.get("qwen25coder14b"), Some(&41.8));

        let sample_ep = serde_json::json!({
            "Qwen2.5-Coder-14B-Instruct": {
                "pass@1": { "humaneval+": 88.4, "mbpp+": 79.2 }
            }
        });
        let ep = parse_evalplus_json(&sample_ep);
        assert_eq!(ep.get("qwen25coder14binstruct"), Some(&(88.4, 79.2)));

        assert!(is_spam_or_non_text_repo(
            "AtomicChat/Qwen4-35B-Uncensored-GGUF",
            "qwen4",
            &[]
        ));
        assert!(is_spam_or_non_text_repo(
            "abenzerps/Qwen-Image-2.1-Turbo",
            "qwen_image",
            &[]
        ));
        assert!(!is_spam_or_non_text_repo(
            "yuxinlu1/gemma-4-12B-coder-fable5-composer2.5-v1-GGUF",
            "gemma4",
            &["gguf".into()]
        ));
    }
}
