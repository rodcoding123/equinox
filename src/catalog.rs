use crate::config::HardwareProfile;
use crate::profile_advisor::{
    AiSquadScenario, ArenaModelEvidence, LocalDuoRecommendation, ResolvedUserProfile,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkScore {
    /// Human-friendly category in Portuguese (e.g. "Agentes", "Código", "Raciocínio")
    pub label: String,
    /// Official benchmark name (e.g. "SWE-bench Verified", "LiveCodeBench v6", "Aider Polyglot")
    pub benchmark: String,
    /// Numeric percentage 0..100 for bar width
    pub score: f32,
    /// Display string (e.g. "68.0%", "88.4%")
    pub display: String,
    /// Attribution tag (e.g. "Publicado", "Aider ao vivo", "EvalPlus ao vivo", "AA Index")
    #[serde(default)]
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ModelAxisScores {
    /// Coding accuracy (0..100)
    pub code: u8,
    /// Multi-step agentic repo editing & tool calling (0..100)
    pub agents: u8,
    /// Deep logic, debugging & math reasoning (0..100)
    pub reasoning: u8,
    /// Efficiency on THIS machine: quality per GB VRAM + zero-spill stability (0..100)
    pub efficiency: u8,
    /// Weighted match score for the selected use case & hardware (0..100)
    pub overall: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LiveModelIntel {
    pub hf_likes: Option<u64>,
    pub hf_downloads: Option<u64>,
    pub hf_trending: Option<f64>,
    pub aider_polyglot_pct: Option<f32>,
    pub evalplus_humaneval_pct: Option<f32>,
    pub evalplus_mbpp_pct: Option<f32>,
    pub aa_intelligence_index: Option<f32>,
    pub aa_coding_index: Option<f32>,
    pub aa_speed_tps: Option<f32>,
    pub sources: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalPerfStats {
    pub tasks_run: u64,
    pub avg_quality: f32,
    pub avg_duration_secs: f32,
    pub success_rate_pct: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HfDiscoveredGem {
    pub repo_id: String,
    pub ollama_pull_ref: String,
    pub display_name: String,
    pub architecture: String,
    pub params_b: f32,
    pub est_q4_gb: f32,
    pub context_k: u32,
    pub likes: u64,
    pub downloads: u64,
    pub trending_score: f64,
    /// 0..100 hidden-gem score combining love ratio (likes/downloads), coding/reasoning focus & hardware fit
    pub gem_score: u8,
    /// "ideal" | "good" | "tight" | "too_heavy"
    pub fit: String,
    pub fit_label: String,
    pub why_gem_pt: String,
    pub already_installed: bool,
    /// C15-M06: Exact resolved installed Ollama tag (when unambiguous) so HF Radar Use submits the exact tag!
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_tag: Option<String>,
    pub active: bool,
    /// F-H02: Canonical loopback Ollama endpoint whose inventory & install/uninstall target this gem belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_endpoint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelSpec {
    pub id: String,
    pub name: String,
    pub family: String,
    pub architecture: String,
    pub params_label: String,
    pub context_k: u32,
    pub license: String,
    /// "mainstream" | "hidden_gem" | "specialist"
    pub tier: String,
    pub tagline: String,
    pub reason: String,
    pub tradeoff: String,
    /// "ollama" | "llama_server_qwen4"
    pub install_method: String,
    /// Exact verified Ollama tag or HuggingFace repo ID
    pub source_ref: String,
    pub hf_repo: Option<String>,
    /// Verified real download footprint in GB
    pub size_gb: f32,
    /// Realistic 32K KV-cache VRAM overhead in GB (Mamba-2 hybrids use ~3x less!)
    pub kv_cache_gb: f32,
    pub min_vram_gb: f32,
    pub ideal_vram_gb: f32,
    pub min_ram_gb: f32,
    /// "coding" | "reasoning" | "balanced" | "fast" | "gems"
    pub best_for: Vec<String>,
    pub speed_hint: String,
    pub highlights: Vec<String>,
    pub code_score: u8,
    pub agent_score: u8,
    pub reasoning_score: u8,
    pub tool_score: u8,
    pub benchmarks: Vec<BenchmarkScore>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelRecommendation {
    pub id: String,
    pub name: String,
    pub family: String,
    pub architecture: String,
    pub params_label: String,
    pub context_k: u32,
    pub license: String,
    pub tier: String,
    pub tagline: String,
    pub reason: String,
    pub tradeoff: String,
    pub install_method: String,
    pub source_ref: String,
    pub hf_repo: Option<String>,
    pub size_gb: f32,
    pub kv_cache_gb: f32,
    pub total_vram_needed_gb: f32,
    pub ram_spill_gb: f32,
    pub vram_headroom_gb: f32,
    pub speed_hint: String,
    pub highlights: Vec<String>,
    pub best_for: Vec<String>,
    pub scores: ModelAxisScores,
    pub benchmarks: Vec<BenchmarkScore>,
    pub live_intel: Option<LiveModelIntel>,
    pub local_perf: Option<LocalPerfStats>,
    /// Personalized match score (0..100) fusing user profile, stack, multitask load & Arena runs
    #[serde(default)]
    pub profile_match: u8,
    /// Short 1-3 human pills explaining why this model fits THIS user
    #[serde(default)]
    pub profile_reasons_pt: Vec<String>,
    /// Empirical Arena score/speed/blind-wins measured on THIS user's GPU
    #[serde(default)]
    pub arena_perf: Option<ArenaModelEvidence>,
    /// "ideal" | "good" | "tight" | "too_heavy"
    pub fit: String,
    pub fit_label: String,
    pub fit_detail_pt: String,
    pub why_for_you_pt: String,
    #[serde(default)]
    pub placement: crate::config::ModelPlacement,
    #[serde(default)]
    pub recommended_backend: String,
    /// F-H02: Canonical target endpoint identity (preserving case-sensitive gateway prefixes) bound to this card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_endpoint: Option<String>,
    pub recommended: bool,
    pub already_installed: bool,
    /// C13-H01: Exact resolved tag observed in the backend inventory (e.g. `rnj-1:latest`), frozen
    /// into Studio uninstall confirmations so tag rotation can NEVER redirect deletion silently!
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_tag: Option<String>,
    pub active: bool,
    /// R3-MAG: Populated when Magnitude's local hardware probe assessed this exact model on THIS PC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub magnitude_assessed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speculative_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_tps: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub residency_mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogResponse {
    pub use_case: String,
    pub hardware_tier_label: String,
    pub effective_vram_gb: f32,
    pub usable_vram_gb: f32,
    pub ram_gb: f32,
    pub advisor_headline_pt: String,
    pub advisor_detail_pt: String,
    pub active_sources: Vec<String>,
    pub aa_key_configured: bool,
    pub intel_updated_at: Option<String>,
    #[serde(default)]
    pub profile: Option<ResolvedUserProfile>,
    #[serde(default)]
    pub local_duo: Option<LocalDuoRecommendation>,
    #[serde(default)]
    pub ai_squad: Vec<AiSquadScenario>,
    #[serde(default)]
    pub next_tip_pt: Option<String>,
    pub models: Vec<ModelRecommendation>,
    pub hf_gems: Vec<HfDiscoveredGem>,
}

fn bm(label: &str, benchmark: &str, score: f32, display: &str) -> BenchmarkScore {
    BenchmarkScore {
        label: label.into(),
        benchmark: benchmark.into(),
        score,
        display: display.into(),
        source: "Publicado".into(),
    }
}

pub fn all_models() -> Vec<ModelSpec> {
    vec![
        // ========================
        // 1. SWEET SPOT 12–16 GB VRAM (100% GPU · Zero RAM spill)
        // ========================
        ModelSpec {
            id: "devstral-small-2".into(),
            name: "Devstral Small 2 (24B)".into(),
            family: "Mistral".into(),
            architecture: "Dense".into(),
            params_label: "24B".into(),
            context_k: 128,
            license: "Apache 2.0".into(),
            tier: "specialist".into(),
            tagline: "Rei de agentes de código e diffs em 16 GB VRAM".into(),
            reason: "Criado pela Mistral + All Hands AI especificamente para edição agêntica de repositórios, leitura de múltiplos arquivos e tool-calling (68% no SWE-bench Verified).".into(),
            tradeoff: "Usa quase toda a VRAM em placas de 16 GB (contexto curto ~16–24K) — melhor quando não há outros processos pesados na GPU.".into(),
            install_method: "ollama".into(),
            source_ref: "devstral-small-2".into(),
            hf_repo: Some("mistralai/Devstral-Small-2505".into()),
            size_gb: 14.1,
            kv_cache_gb: 2.0,
            min_vram_gb: 14.5,
            ideal_vram_gb: 18.0,
            min_ram_gb: 24.0,
            best_for: vec!["coding".into()],
            speed_hint: "~32–48 tok/s".into(),
            highlights: vec!["68% SWE-bench".into(), "Mistral + All Hands".into(), "Apache 2.0".into()],
            code_score: 82,
            agent_score: 94,
            reasoning_score: 76,
            tool_score: 93,
            benchmarks: vec![
                bm("Agentes", "SWE-bench Verified", 68.0, "68.0%"),
                bm("Código", "LiveCodeBench", 48.0, "48.0%"),
                bm("Ferramentas", "Tool Calling / Diffs", 91.0, "Elite"),
            ],
        },
        ModelSpec {
            id: "qwen2.5-coder:14b".into(),
            name: "Qwen 2.5 Coder 14B".into(),
            family: "Qwen".into(),
            architecture: "Dense".into(),
            params_label: "14B".into(),
            context_k: 128,
            license: "Apache 2.0".into(),
            tier: "specialist".into(),
            tagline: "Especialista puro em código com 4+ GB de folga em 16 GB".into(),
            reason: "Com 8.4 GB reais, roda 100% dentro de GPUs 12–16 GB com folga enorme para contexto longo, zero spill na RAM e altíssima fidelidade em testes unitários, TypeScript, Python e Rust.".into(),
            tradeoff: "Não tem cadeia de pensamento longa para matemática avançada — brilha em micro-fatias cirúrgicas e código limpo.".into(),
            install_method: "ollama".into(),
            source_ref: "qwen2.5-coder:14b".into(),
            hf_repo: Some("Qwen/Qwen2.5-Coder-14B-Instruct".into()),
            size_gb: 8.4,
            kv_cache_gb: 2.1,
            min_vram_gb: 10.5,
            ideal_vram_gb: 12.0,
            min_ram_gb: 16.0,
            best_for: vec!["coding".into(), "balanced".into()],
            speed_hint: "~55–80 tok/s".into(),
            highlights: vec!["100% GPU · 0 RAM".into(), "88.4% HumanEval+".into(), "Zero recusas".into()],
            code_score: 89,
            agent_score: 82,
            reasoning_score: 75,
            tool_score: 86,
            benchmarks: vec![
                bm("Código", "EvalPlus HumanEval+", 88.4, "88.4%"),
                bm("Código", "MBPP+", 79.2, "79.2%"),
                bm("Estabilidade", "Sem spill / sem recusa", 95.0, "95%"),
            ],
        },
        ModelSpec {
            id: "cogito:14b".into(),
            name: "Cogito 14B (DeepCogito)".into(),
            family: "Cogito".into(),
            architecture: "Dense".into(),
            params_label: "14B".into(),
            context_k: 128,
            license: "Apache 2.0".into(),
            tier: "hidden_gem".into(),
            tagline: "Joia escondida: raciocínio híbrido IDA superando pares de 14B".into(),
            reason: "Treinado com Iterated Distillation & Amplification (IDA), supera Qwen e Llama do mesmo tamanho em raciocínio, instruções estruturadas e tool calling — rodando 100% na VRAM com apenas 8.4 GB.".into(),
            tradeoff: "Menos conhecido na comunidade, mas consistente e sem desperdício de tokens em 'thinking' infinito.".into(),
            install_method: "ollama".into(),
            source_ref: "cogito:14b".into(),
            hf_repo: Some("deepcogito/cogito-v1-preview-qwen-14B".into()),
            size_gb: 8.4,
            kv_cache_gb: 2.1,
            min_vram_gb: 10.5,
            ideal_vram_gb: 12.0,
            min_ram_gb: 16.0,
            best_for: vec!["gems".into(), "coding".into(), "reasoning".into(), "balanced".into()],
            speed_hint: "~55–78 tok/s".into(),
            highlights: vec!["Joia Escondida".into(), "100% GPU · 8.4 GB".into(), "Raciocínio Híbrido".into()],
            code_score: 84,
            agent_score: 83,
            reasoning_score: 88,
            tool_score: 87,
            benchmarks: vec![
                bm("Raciocínio", "MMLU-Pro", 71.5, "71.5%"),
                bm("Instruções", "IFEval", 86.2, "86.2%"),
                bm("Código", "LiveCodeBench", 64.0, "64.0%"),
            ],
        },
        ModelSpec {
            id: "qwen3:14b".into(),
            name: "Qwen 3 14B (Híbrido)".into(),
            family: "Qwen".into(),
            architecture: "Dense".into(),
            params_label: "14B".into(),
            context_k: 128,
            license: "Apache 2.0".into(),
            tier: "mainstream".into(),
            tagline: "Equilíbrio moderno: alterna modo rápido e pensamento profundo".into(),
            reason: "8.6 GB reais com excelente aderência a JSON/ferramentas e português natural — cabe com sobra em GPUs de 12–16 GB mantendo o PC leve.".into(),
            tradeoff: "Em modo 'thinking' gasta mais tokens; o Equinox desativa automaticamente em chamadas rápidas.".into(),
            install_method: "ollama".into(),
            source_ref: "qwen3:14b".into(),
            hf_repo: Some("Qwen/Qwen3-14B".into()),
            size_gb: 8.6,
            kv_cache_gb: 2.1,
            min_vram_gb: 10.5,
            ideal_vram_gb: 12.5,
            min_ram_gb: 16.0,
            best_for: vec!["balanced".into(), "coding".into(), "reasoning".into()],
            speed_hint: "~52–75 tok/s".into(),
            highlights: vec!["100% GPU · 8.6 GB".into(), "Tool Calling forte".into(), "Apache 2.0".into()],
            code_score: 84,
            agent_score: 84,
            reasoning_score: 85,
            tool_score: 89,
            benchmarks: vec![
                bm("Código", "LiveCodeBench", 67.5, "67.5%"),
                bm("Ferramentas", "BFCL v3", 70.4, "70.4%"),
                bm("Raciocínio", "GPQA Diamond", 64.0, "64.0%"),
            ],
        },
        ModelSpec {
            id: "qwen3.5:9b".into(),
            name: "Qwen 3.5 9B".into(),
            family: "Qwen".into(),
            architecture: "Dense".into(),
            params_label: "9B".into(),
            context_k: 256,
            license: "Apache 2.0".into(),
            tier: "mainstream".into(),
            tagline: "Ultra-ágil em 6.1 GB: 51% SWE deixando 8+ GB de VRAM livres".into(),
            reason: "Surpreende no SWE-bench (51.2%) e LiveCodeBench (69.8%) ocupando apenas 6.1 GB — ideal para quem roda 3 IAs + IDE + navegador sem nunca travar a RAM.".into(),
            tradeoff: "Para arquivos >450 linhas ou lógica multi-arquivo pesada, modelos 14B–24B erram menos.".into(),
            install_method: "ollama".into(),
            source_ref: "qwen3.5:9b".into(),
            hf_repo: Some("Qwen/Qwen3.5-9B".into()),
            size_gb: 6.1,
            kv_cache_gb: 1.6,
            min_vram_gb: 7.5,
            ideal_vram_gb: 9.0,
            min_ram_gb: 12.0,
            best_for: vec!["fast".into(), "coding".into(), "balanced".into()],
            speed_hint: "~75–115 tok/s".into(),
            highlights: vec!["6.1 GB · 0 spill".into(), "51.2% SWE-bench".into(), "Ideal c/ 3 IAs".into()],
            code_score: 83,
            agent_score: 81,
            reasoning_score: 79,
            tool_score: 85,
            benchmarks: vec![
                bm("Agentes", "SWE-bench Verified", 51.2, "51.2%"),
                bm("Código", "LiveCodeBench v6", 69.8, "69.8%"),
            ],
        },
        ModelSpec {
            id: "phi4-reasoning".into(),
            name: "Phi-4 Reasoning (14B)".into(),
            family: "Microsoft".into(),
            architecture: "Dense".into(),
            params_label: "14B".into(),
            context_k: 32,
            license: "MIT".into(),
            tier: "hidden_gem".into(),
            tagline: "Joia escondida: raciocínio científico e algorítmico nível 70B".into(),
            reason: "A Microsoft treinou o Phi-4-Reasoning em cadeias sintéticas verificadas — bate 77.8% em GPQA Diamond e brilha em debugging lógico, SQL complexo e algoritmos em apenas 10.4 GB.".into(),
            tradeoff: "Janela de contexto menor (32K) e menos focado em edição multi-arquivo de repositório.".into(),
            install_method: "ollama".into(),
            source_ref: "phi4-reasoning".into(),
            hf_repo: Some("microsoft/Phi-4-reasoning".into()),
            size_gb: 10.4,
            kv_cache_gb: 1.8,
            min_vram_gb: 12.0,
            ideal_vram_gb: 14.0,
            min_ram_gb: 16.0,
            best_for: vec!["reasoning".into(), "gems".into(), "coding".into()],
            speed_hint: "~45–68 tok/s".into(),
            highlights: vec!["Joia Escondida".into(), "77.8% GPQA".into(), "MIT · 100% GPU".into()],
            code_score: 81,
            agent_score: 70,
            reasoning_score: 92,
            tool_score: 76,
            benchmarks: vec![
                bm("Raciocínio", "GPQA Diamond", 77.8, "77.8%"),
                bm("Código", "LiveCodeBench", 55.0, "55.0%"),
                bm("Matemática", "AIME / MATH", 88.0, "88.0%"),
            ],
        },
        ModelSpec {
            id: "deepseek-r1:14b".into(),
            name: "DeepSeek-R1 Distill 14B".into(),
            family: "DeepSeek".into(),
            architecture: "Dense".into(),
            params_label: "14B".into(),
            context_k: 128,
            license: "MIT".into(),
            tier: "specialist".into(),
            tagline: "Especialista em cadeia de pensamento e debug difícil em 8.4 GB".into(),
            reason: "Destilação do DeepSeek-R1 sobre Qwen-14B: excelente para investigar causas-raiz complexas, matemática e provas lógicas rodando 100% na GPU.".into(),
            tradeoff: "Gera blocos `<think>` verbosos — ótimo para análise/debug, menos indicado para tool-calling ultra-rápido.".into(),
            install_method: "ollama".into(),
            source_ref: "deepseek-r1:14b".into(),
            hf_repo: Some("deepseek-ai/DeepSeek-R1-Distill-Qwen-14B".into()),
            size_gb: 8.4,
            kv_cache_gb: 2.1,
            min_vram_gb: 10.5,
            ideal_vram_gb: 12.0,
            min_ram_gb: 16.0,
            best_for: vec!["reasoning".into()],
            speed_hint: "~55–78 tok/s".into(),
            highlights: vec!["Cadeia R1".into(), "8.4 GB · MIT".into(), "Debug lógico".into()],
            code_score: 78,
            agent_score: 64,
            reasoning_score: 89,
            tool_score: 68,
            benchmarks: vec![
                bm("Matemática", "MATH-500", 93.9, "93.9%"),
                bm("Código", "LiveCodeBench", 53.1, "53.1%"),
                bm("Raciocínio", "GPQA Diamond", 59.1, "59.1%"),
            ],
        },
        ModelSpec {
            id: "mistral-small3.2".into(),
            name: "Mistral Small 3.2 (24B)".into(),
            family: "Mistral".into(),
            architecture: "Dense".into(),
            params_label: "24B".into(),
            context_k: 128,
            license: "Apache 2.0".into(),
            tier: "hidden_gem".into(),
            tagline: "Joia escondida: 24B sem frescuras, visão + tool-calling cirúrgico".into(),
            reason: "Versão refinada 2506 da Mistral: corrige erros de repetição, entrega function-calling rock-solid em JSON e visão nativa sem recusas chatas — cabe justo em 16 GB.".into(),
            tradeoff: "Não é um modelo de 'reasoning' profundo; brilha em automação, JSON, resumos visuais e código direto.".into(),
            install_method: "ollama".into(),
            source_ref: "mistral-small3.2".into(),
            hf_repo: Some("mistralai/Mistral-Small-3.2-24B-Instruct-2506".into()),
            size_gb: 14.1,
            kv_cache_gb: 2.0,
            min_vram_gb: 14.5,
            ideal_vram_gb: 18.0,
            min_ram_gb: 24.0,
            best_for: vec!["gems".into(), "balanced".into(), "coding".into()],
            speed_hint: "~32–48 tok/s".into(),
            highlights: vec!["Joia Escondida".into(), "JSON & Tools 92%".into(), "Visão + 128K".into()],
            code_score: 79,
            agent_score: 82,
            reasoning_score: 77,
            tool_score: 92,
            benchmarks: vec![
                bm("Ferramentas", "Tool Calling / JSON", 92.0, "92.0%"),
                bm("Geral", "MMLU-Pro", 70.0, "70.0%"),
                bm("Instruções", "IFEval", 88.0, "88.0%"),
            ],
        },
        ModelSpec {
            id: "gpt-oss:20b".into(),
            name: "GPT-OSS 20B (OpenAI MoE)".into(),
            family: "OpenAI".into(),
            architecture: "MoE".into(),
            params_label: "21B (3.6B ativos)".into(),
            context_k: 128,
            license: "Apache 2.0".into(),
            tier: "mainstream".into(),
            tagline: "MoE aberto da OpenAI: velocidade absurda em 12.8 GB".into(),
            reason: "Com apenas 3.6B parâmetros ativos por token, dispara 60–95 tok/s dentro de 16 GB VRAM com 60.7% em SWE-bench e ótimo raciocínio geral.".into(),
            tradeoff: "Pode ter falsas recusas em edições defensivas ou gastar passos extras em tool-calling complexo.".into(),
            install_method: "ollama".into(),
            source_ref: "gpt-oss:20b".into(),
            hf_repo: Some("openai/gpt-oss-20b".into()),
            size_gb: 12.8,
            kv_cache_gb: 1.9,
            min_vram_gb: 13.5,
            ideal_vram_gb: 16.0,
            min_ram_gb: 16.0,
            best_for: vec!["balanced".into(), "reasoning".into(), "coding".into()],
            speed_hint: "~60–95 tok/s".into(),
            highlights: vec!["MoE 3.6B ativos".into(), "60.7% SWE-bench".into(), "100% GPU 16 GB".into()],
            code_score: 83,
            agent_score: 81,
            reasoning_score: 86,
            tool_score: 80,
            benchmarks: vec![
                bm("Agentes", "SWE-bench Verified", 60.7, "60.7%"),
                bm("Código", "LiveCodeBench (high)", 70.0, "70.0%"),
            ],
        },
        ModelSpec {
            id: "gemma4:12b".into(),
            name: "Gemma 4 12B (Google)".into(),
            family: "Google".into(),
            architecture: "Dense".into(),
            params_label: "12B".into(),
            context_k: 128,
            license: "Gemma".into(),
            tier: "mainstream".into(),
            tagline: "Multimodal rápido com português excelente em 7.5 GB".into(),
            reason: "Ótimo em resumos executivos, wikis, texto em português e leitura de imagens/prints — cabe inteiro em GPUs de 10–16 GB com muita folga.".into(),
            tradeoff: "Para refatoração pesada de agentes SWE, Devstral ou Qwen Coder ainda são mais precisos.".into(),
            install_method: "ollama".into(),
            source_ref: "gemma4:12b".into(),
            hf_repo: Some("google/gemma-4-12b-it".into()),
            size_gb: 7.5,
            kv_cache_gb: 1.8,
            min_vram_gb: 9.0,
            ideal_vram_gb: 11.0,
            min_ram_gb: 16.0,
            best_for: vec!["balanced".into(), "fast".into()],
            speed_hint: "~60–90 tok/s".into(),
            highlights: vec!["7.5 GB · 100% GPU".into(), "Português + Visão".into(), "Google Gemma 4".into()],
            code_score: 79,
            agent_score: 71,
            reasoning_score: 81,
            tool_score: 78,
            benchmarks: vec![
                bm("Geral", "MMLU-Pro", 77.2, "77.2%"),
                bm("Código", "LiveCodeBench v6", 72.0, "72.0%"),
                bm("Conhecimento", "MMLU", 85.9, "85.9%"),
            ],
        },

        // ========================
        // 2. ULTRA-LIGHTWEIGHT HIDDEN GEMS (4–8 GB VRAM & Laptops)
        // ========================
        ModelSpec {
            id: "rnj-1".into(),
            name: "RNJ-1 (Essential AI 8B)".into(),
            family: "Essential AI".into(),
            architecture: "Dense".into(),
            params_label: "8B".into(),
            context_k: 32,
            license: "Apache 2.0".into(),
            tier: "hidden_gem".into(),
            tagline: "Joia escondida de 4.8 GB: treinado do zero para código & STEM".into(),
            reason: "Criado pelos autores originais do paper Transformer (Essential AI) focado em código e raciocínio técnico — desempenho surpreendente ocupando só 4.8 GB.".into(),
            tradeoff: "Janela de 32K e menos conhecido; perfeito para micro-fatias rápidas, testes e PCs de 6–8 GB VRAM.".into(),
            install_method: "ollama".into(),
            source_ref: "rnj-1".into(),
            hf_repo: Some("EssentialAI/rnj-1-instruct".into()),
            size_gb: 4.8,
            kv_cache_gb: 1.2,
            min_vram_gb: 6.0,
            ideal_vram_gb: 7.5,
            min_ram_gb: 12.0,
            best_for: vec!["gems".into(), "fast".into(), "coding".into()],
            speed_hint: "~85–130 tok/s".into(),
            highlights: vec!["Joia Escondida".into(), "4.8 GB · Apache 2.0".into(), "Código & STEM".into()],
            code_score: 79,
            agent_score: 74,
            reasoning_score: 77,
            tool_score: 79,
            benchmarks: vec![
                bm("Código", "Código & STEM 8B", 79.0, "Top 8B"),
                bm("Eficiência", "4.8 GB VRAM total", 96.0, "Ultra-leve"),
            ],
        },
        ModelSpec {
            id: "granite4:tiny-h".into(),
            name: "Granite 4 Tiny-H (IBM Mamba-2)".into(),
            family: "IBM".into(),
            architecture: "Hybrid Mamba-2".into(),
            params_label: "7B MoE (1B ativo)".into(),
            context_k: 128,
            license: "Apache 2.0".into(),
            tier: "hidden_gem".into(),
            tagline: "Joia escondida Mamba-2: KV cache minúsculo e JSON impecável".into(),
            reason: "Arquitetura híbrida Mamba-2 + MoE da IBM (3.9 GB): consome ~70% menos memória em contextos longos que Transformers comuns e raramente quebra schemas JSON/ferramentas.".into(),
            tradeoff: "Focado em velocidade, RAG, resumos e chamadas de ferramenta — não substitui modelos 14B+ em algoritmos complexos.".into(),
            install_method: "ollama".into(),
            source_ref: "granite4:tiny-h".into(),
            hf_repo: Some("ibm-granite/granite-4.0-h-tiny".into()),
            size_gb: 3.9,
            kv_cache_gb: 0.6,
            min_vram_gb: 4.5,
            ideal_vram_gb: 6.0,
            min_ram_gb: 8.0,
            best_for: vec!["gems".into(), "fast".into(), "balanced".into()],
            speed_hint: "~110–170 tok/s".into(),
            highlights: vec!["Joia Mamba-2".into(), "3.9 GB · 0.6 GB ctx".into(), "JSON/Tools Elite".into()],
            code_score: 72,
            agent_score: 76,
            reasoning_score: 71,
            tool_score: 90,
            benchmarks: vec![
                bm("Ferramentas", "BFCL / Enterprise JSON", 88.0, "88.0%"),
                bm("Memória", "KV Cache Mamba-2", 97.0, "-70% RAM"),
            ],
        },
        ModelSpec {
            id: "olmo-3:7b".into(),
            name: "OLMo 3 7B (AllenAI 100% Open)".into(),
            family: "AllenAI".into(),
            architecture: "Dense".into(),
            params_label: "7B".into(),
            context_k: 64,
            license: "Apache 2.0".into(),
            tier: "hidden_gem".into(),
            tagline: "Joia escondida: dados, código e pesos 100% abertos em 4.2 GB".into(),
            reason: "Lançamento mais novo do Allen Institute for AI: transparência total de treino sem caixa-preta, excelente relação qualidade/GB para notebooks e GPUs de 8 GB.".into(),
            tradeoff: "Menos especializado em diffs grandes do que modelos 14B–24B.".into(),
            install_method: "ollama".into(),
            source_ref: "olmo-3:7b".into(),
            hf_repo: Some("allenai/Olmo-3-7B-Instruct".into()),
            size_gb: 4.2,
            kv_cache_gb: 1.2,
            min_vram_gb: 5.5,
            ideal_vram_gb: 7.0,
            min_ram_gb: 8.0,
            best_for: vec!["gems".into(), "fast".into(), "balanced".into()],
            speed_hint: "~85–130 tok/s".into(),
            highlights: vec!["Joia Open Data".into(), "4.2 GB · Apache 2.0".into(), "Roda em 8 GB".into()],
            code_score: 74,
            agent_score: 70,
            reasoning_score: 76,
            tool_score: 78,
            benchmarks: vec![
                bm("Geral", "MMLU-Pro / IFEval", 76.0, "Top Open 7B"),
                bm("Transparência", "Dados + Código Abertos", 100.0, "100% Open"),
            ],
        },
        ModelSpec {
            id: "gemma4:e4b".into(),
            name: "Gemma 4 E4B (Edge)".into(),
            family: "Google".into(),
            architecture: "Dense".into(),
            params_label: "4B Efetivo".into(),
            context_k: 128,
            license: "Gemma".into(),
            tier: "mainstream".into(),
            tagline: "Roda até em notebooks sem GPU dedicada".into(),
            reason: "Pensado pela Google para dispositivos comuns e laptops (6.1 GB): faz resumos, wikis, triagens e tarefas corriqueiras sem exigir placa gamer.".into(),
            tradeoff: "Indicado para notebook/CPU ou tarefas leves; em GPU de 12–16 GB prefira Qwen 3.5 9B ou Qwen 2.5 Coder 14B.".into(),
            install_method: "ollama".into(),
            source_ref: "gemma4:e4b".into(),
            hf_repo: Some("google/gemma-4-E4B-it".into()),
            size_gb: 6.1,
            kv_cache_gb: 1.2,
            min_vram_gb: 0.0,
            ideal_vram_gb: 7.5,
            min_ram_gb: 12.0,
            best_for: vec!["fast".into(), "balanced".into()],
            speed_hint: "~65–110 tok/s".into(),
            highlights: vec!["Roda em CPU/Laptop".into(), "Multimodal".into(), "Google Edge".into()],
            code_score: 64,
            agent_score: 58,
            reasoning_score: 69,
            tool_score: 72,
            benchmarks: vec![
                bm("Geral", "MMLU-Pro", 69.4, "69.4%"),
                bm("Código", "LiveCodeBench v6", 52.0, "52.0%"),
            ],
        },

        // ========================
        // 3. HEAVYWEIGHTS & 24 GB+ / HYBRID TIER (Honest size math!)
        // ========================
        ModelSpec {
            id: "glm-4.7-flash".into(),
            name: "GLM-4.7 Flash (Z.ai 30B MoE)".into(),
            family: "GLM".into(),
            architecture: "MoE".into(),
            params_label: "30B (3B ativos)".into(),
            context_k: 198,
            license: "MIT".into(),
            tier: "hidden_gem".into(),
            tagline: "Joia fora do radar ocidental: 59.2% SWE + UI/Frontend absurdo".into(),
            reason: "Lançamento da Z.ai (Zhipu) com 30B MoE (só 3B ativos), 198K contexto e parser nativo de ferramentas — brilha em frontend, código e agentes onde poucos olham.".into(),
            tradeoff: "Com 17.7 GB, roda 100% GPU em 24 GB VRAM; em 16 GB faz spill parcial (~4–5 GB) para RAM.".into(),
            install_method: "ollama".into(),
            source_ref: "glm-4.7-flash".into(),
            hf_repo: Some("zai-org/GLM-4.7-Flash".into()),
            size_gb: 17.7,
            kv_cache_gb: 2.3,
            min_vram_gb: 16.0,
            ideal_vram_gb: 22.0,
            min_ram_gb: 28.0,
            best_for: vec!["gems".into(), "coding".into(), "balanced".into()],
            speed_hint: "~35–65 tok/s (24 GB) / ~18 tok/s (16 GB)".into(),
            highlights: vec!["Joia Escondida".into(), "59.2% SWE · 198K".into(), "MIT · MoE 3B".into()],
            code_score: 88,
            agent_score: 90,
            reasoning_score: 86,
            tool_score: 90,
            benchmarks: vec![
                bm("Agentes", "SWE-bench Verified", 59.2, "59.2%"),
                bm("Código", "LiveCodeBench", 64.0, "64.0%"),
                bm("Contexto", "Janela nativa", 92.0, "198K"),
            ],
        },
        ModelSpec {
            id: "qwen3.5:27b".into(),
            name: "Qwen 3.5 27B (Dense)".into(),
            family: "Qwen".into(),
            architecture: "Dense".into(),
            params_label: "27B".into(),
            context_k: 256,
            license: "Apache 2.0".into(),
            tier: "mainstream".into(),
            tagline: "Teto denso para 24 GB VRAM (ou híbrido em 16 GB + 32 GB RAM)".into(),
            reason: "Qualidade densa de 27B parâmetros com contexto 256K — salta um patamar real em engenharia de software e raciocínio complexo.".into(),
            tradeoff: "16.3 GB excede placas de 16 GB com KV cache (spill parcial em RAM); ideal em RTX 4090 / 24 GB+ ou Mac 32 GB+.".into(),
            install_method: "ollama".into(),
            source_ref: "qwen3.5:27b".into(),
            hf_repo: Some("Qwen/Qwen3.5-27B".into()),
            size_gb: 16.3,
            kv_cache_gb: 2.6,
            min_vram_gb: 16.0,
            ideal_vram_gb: 22.0,
            min_ram_gb: 28.0,
            best_for: vec!["coding".into(), "reasoning".into()],
            speed_hint: "~30–45 tok/s (24 GB) / ~14 tok/s (16 GB)".into(),
            highlights: vec!["27B Denso".into(), "Contexto 256K".into(), "Ideal 24 GB+".into()],
            code_score: 91,
            agent_score: 90,
            reasoning_score: 91,
            tool_score: 90,
            benchmarks: vec![
                bm("Agentes", "SWE-bench Verified", 66.0, "66.0%"),
                bm("Código", "LiveCodeBench v6", 74.5, "74.5%"),
            ],
        },
        ModelSpec {
            id: "qwen3-coder".into(),
            name: "Qwen3-Coder (30B-A3B)".into(),
            family: "Qwen".into(),
            architecture: "MoE".into(),
            params_label: "30B (3B ativos)".into(),
            context_k: 256,
            license: "Apache 2.0".into(),
            tier: "specialist".into(),
            tagline: "MoE especialista em repositórios e contexto 256K".into(),
            reason: "Treinado 100% em engenharia de software multi-arquivo com apenas 3B ativos por token — muito rápido em placas de 24 GB VRAM.".into(),
            tradeoff: "17.3 GB no Ollama: em GPU de 16 GB faz spill para RAM e cai velocidade; ótimo em 24 GB+.".into(),
            install_method: "ollama".into(),
            source_ref: "qwen3-coder".into(),
            hf_repo: Some("Qwen/Qwen3-Coder-30B-A3B-Instruct".into()),
            size_gb: 17.3,
            kv_cache_gb: 2.4,
            min_vram_gb: 16.0,
            ideal_vram_gb: 22.0,
            min_ram_gb: 28.0,
            best_for: vec!["coding".into()],
            speed_hint: "~45–70 tok/s (24 GB) / ~18 tok/s (16 GB)".into(),
            highlights: vec!["MoE Código".into(), "Contexto 256K".into(), "Ideal 24 GB+".into()],
            code_score: 87,
            agent_score: 86,
            reasoning_score: 80,
            tool_score: 85,
            benchmarks: vec![
                bm("Agentes", "SWE-bench Verified", 51.6, "51.6%"),
                bm("Código", "LiveCodeBench v6", 66.0, "66.0%"),
                bm("Ferramentas", "BFCL v3", 62.2, "62.2%"),
            ],
        },
        ModelSpec {
            id: "gemma4:26b".into(),
            name: "Gemma 4 26B (Google MoE)".into(),
            family: "Google".into(),
            architecture: "MoE".into(),
            params_label: "26B (4B ativos)".into(),
            context_k: 128,
            license: "Gemma".into(),
            tier: "mainstream".into(),
            tagline: "Multimodal Google 26B MoE excelente em português e texto".into(),
            reason: "MoE de 26B (4B ativos) da Google: 82.6% em MMLU-Pro, visão nativa e português impecável para análises, relatórios e uso geral.".into(),
            tradeoff: "17.4 GB exige 24 GB VRAM p/ rodar 100% GPU; fraco para agentes SWE (17.4%).".into(),
            install_method: "ollama".into(),
            source_ref: "gemma4:26b".into(),
            hf_repo: Some("google/gemma-4-26b-a4b-it".into()),
            size_gb: 17.4,
            kv_cache_gb: 2.2,
            min_vram_gb: 16.0,
            ideal_vram_gb: 22.0,
            min_ram_gb: 28.0,
            best_for: vec!["balanced".into()],
            speed_hint: "~45–65 tok/s (24 GB)".into(),
            highlights: vec!["82.6% MMLU-Pro".into(), "Visão + Português".into(), "Ideal 24 GB+".into()],
            code_score: 84,
            agent_score: 48,
            reasoning_score: 86,
            tool_score: 76,
            benchmarks: vec![
                bm("Geral", "MMLU-Pro", 82.6, "82.6%"),
                bm("Código", "LiveCodeBench v6", 77.1, "77.1%"),
                bm("Agentes", "SWE-bench Verified", 17.4, "17.4%"),
            ],
        },
        ModelSpec {
            id: "nemotron-3-nano".into(),
            name: "Nemotron-3 Nano (NVIDIA Mamba-2)".into(),
            family: "NVIDIA".into(),
            architecture: "Hybrid Mamba-2".into(),
            params_label: "30B (3B ativos)".into(),
            context_k: 256,
            license: "NVIDIA Open".into(),
            tier: "hidden_gem".into(),
            tagline: "Joia NVIDIA híbrida Mamba-2 MoE para agentes de contexto gigante".into(),
            reason: "Projetado pela NVIDIA combinando Mamba-2 + MoE para alto throughput em fluxos agênticos com contextos enormes sem explodir o KV cache.".into(),
            tradeoff: "22.6 GB no Ollama exige 24 GB+ VRAM (ou Mac 32–64 GB) para rodar sem spill.".into(),
            install_method: "ollama".into(),
            source_ref: "nemotron-3-nano".into(),
            hf_repo: Some("nvidia/NVIDIA-Nemotron-3-Nano-30B-A3B".into()),
            size_gb: 22.6,
            kv_cache_gb: 0.9,
            min_vram_gb: 22.0,
            ideal_vram_gb: 24.0,
            min_ram_gb: 32.0,
            best_for: vec!["gems".into(), "coding".into(), "reasoning".into()],
            speed_hint: "~45–75 tok/s (24 GB+)".into(),
            highlights: vec!["Joia NVIDIA Mamba-2".into(), "KV Cache -70%".into(), "24 GB+ VRAM".into()],
            code_score: 85,
            agent_score: 79,
            reasoning_score: 84,
            tool_score: 88,
            benchmarks: vec![
                bm("Código", "LiveCodeBench", 67.0, "67.0%"),
                bm("Agentes", "SWE-bench Verified", 38.8, "38.8%"),
                bm("Memória", "KV Cache Mamba-2", 95.0, "0.9 GB ctx"),
            ],
        },
        ModelSpec {
            id: "qwen4-fable5".into(),
            name: "Qwen4 35B Coding (Fable-5 IQ4_XS)".into(),
            family: "Qwen".into(),
            architecture: "MoE + PLE".into(),
            params_label: "35B (3B ativos)".into(),
            context_k: 128,
            license: "Apache 2.0".into(),
            tier: "specialist".into(),
            tagline: "Destilado de código via llama-server (híbrido GPU + RAM)".into(),
            reason: "Ajustado em trajetórias avançadas de código sobre o Qwen4-35B com tabela PLE separada — roda em modo híbrido GPU+RAM via llama-server CUDA.".into(),
            tradeoff: "Precisa de ~15 GB de RAM livre além dos 16 GB de VRAM — evite quando estiver com 3 IAs e vários projetos abertos.".into(),
            install_method: "llama_server_qwen4".into(),
            source_ref: "banyohavlusu23/Qwen4-35B-A3B-Fable-5-Coding-Distilled-GGUF".into(),
            hf_repo: Some("banyohavlusu23/Qwen4-35B-A3B-Fable-5-Coding-Distilled-GGUF".into()),
            size_gb: 26.0,
            kv_cache_gb: 2.2,
            min_vram_gb: 15.0,
            ideal_vram_gb: 32.0,
            min_ram_gb: 30.0,
            best_for: vec!["coding".into()],
            speed_hint: "~24–42 tok/s (híbrido)".into(),
            highlights: vec!["Destilado Código".into(), "Híbrido GPU + RAM".into(), "Precisa ~15 GB RAM".into()],
            code_score: 92,
            agent_score: 91,
            reasoning_score: 92,
            tool_score: 90,
            benchmarks: vec![
                bm("Agentes", "DeepSWE + LoRA Fable-5", 64.0, "61.8%+"),
                bm("Código", "LiveCodeBench v6", 78.0, "76.0%+"),
                bm("Ferramentas", "BFCL v4", 80.0, "80.0%"),
                bm("Raciocínio", "GPQA Diamond", 86.9, "86.9%"),
            ],
        },
        ModelSpec {
            id: "qwen4".into(),
            name: "Qwen 4 (35B-A3B Full Ollama)".into(),
            family: "Qwen".into(),
            architecture: "MoE".into(),
            params_label: "35B (3B ativos)".into(),
            context_k: 256,
            license: "Apache 2.0".into(),
            tier: "mainstream".into(),
            tagline: "Flagship Qwen 4 no Ollama (34.4 GB reais — para 48 GB+ / Mac 64 GB)".into(),
            reason: "Versão oficial completa no Ollama com máxima inteligência em código, ferramentas e raciocínio — mas seu download real é de 34.4 GB.".into(),
            tradeoff: "Grande demais para GPUs de 16–24 GB sem spill pesado na RAM; brilha em estações de 48 GB VRAM ou Mac Studio 64 GB+.".into(),
            install_method: "ollama".into(),
            source_ref: "qwen4".into(),
            hf_repo: Some("unsloth/Qwen4-35B-A3B-GGUF".into()),
            size_gb: 34.4,
            kv_cache_gb: 2.4,
            min_vram_gb: 32.0,
            ideal_vram_gb: 40.0,
            min_ram_gb: 48.0,
            best_for: vec!["coding".into(), "reasoning".into(), "balanced".into()],
            speed_hint: "~40–65 tok/s (48 GB+)".into(),
            highlights: vec!["34.4 GB reais".into(), "86.9% GPQA".into(), "48 GB+ / Mac 64 GB".into()],
            code_score: 93,
            agent_score: 92,
            reasoning_score: 94,
            tool_score: 92,
            benchmarks: vec![
                bm("Agentes", "DeepSWE", 61.8, "61.8%"),
                bm("Código", "LiveCodeBench v6", 76.0, "76.0%"),
                bm("Ferramentas", "BFCL v4", 80.0, "80.0%"),
                bm("Raciocínio", "GPQA Diamond", 86.9, "86.9%"),
            ],
        },
        // ========================
        // MAGNITUDE TIERED MoE SPECIALISTS (VRAM -> RAM -> NVMe)
        // ========================
        ModelSpec {
            id: "qwen3-coder-30b-a3b-magnitude".into(),
            name: "Qwen3-Coder 30B-A3B (MoE · Magnitude)".into(),
            family: "Qwen".into(),
            architecture: "Sparse MoE (3B ativos / 30B total)".into(),
            params_label: "30B (3B ativos)".into(),
            context_k: 256,
            license: "Apache 2.0".into(),
            tier: "specialist".into(),
            tagline: "MoE cirúrgico de código via Magnitude (VRAM + RAM) — 3B ativos com inteligência de 30B.".into(),
            reason: "Com apenas 3B de parâmetros ativos por token, o tiering VRAM → RAM do Magnitude entrega velocidade usável em GPUs de 8–16 GB VRAM com saltos fortes em código multi-arquivo.".into(),
            tradeoff: "Requer Magnitude (:10100) + exclusão mútua de VRAM em GPUs ≤16 GB (descarrega Ollama durante a execução).".into(),
            install_method: "magnitude".into(),
            source_ref: "qwen3-coder-30b-a3b".into(),
            hf_repo: Some("Qwen/Qwen3-Coder-30B-A3B-Instruct".into()),
            size_gb: 18.6,
            kv_cache_gb: 1.4,
            min_vram_gb: 8.0,
            ideal_vram_gb: 16.0,
            min_ram_gb: 24.0,
            best_for: vec!["coding".into(), "balanced".into(), "reasoning".into()],
            speed_hint: "~20–45 tok/s via Magnitude".into(),
            highlights: vec!["3B ativos / 30B total".into(), "Tiering VRAM + RAM".into(), "Faixa Coder Dual-Lane".into()],
            code_score: 91,
            agent_score: 90,
            reasoning_score: 88,
            tool_score: 91,
            benchmarks: vec![
                bm("Agentes", "SWE-bench Verified", 64.5, "64.5%"),
                bm("Código", "LiveCodeBench", 72.0, "72.0%"),
                bm("Ferramentas", "BFCL", 82.0, "82.0%"),
                bm("Raciocínio", "Aider Polyglot", 69.0, "69.0%"),
            ],
        },
        ModelSpec {
            id: "glm-4.7-flash-magnitude".into(),
            name: "GLM-4.7 Flash 30B-A3B (MoE · Magnitude)".into(),
            family: "GLM".into(),
            architecture: "Sparse MoE (3B ativos / 30B total)".into(),
            params_label: "30B (3B ativos)".into(),
            context_k: 200,
            license: "MIT".into(),
            tier: "specialist".into(),
            tagline: "MoE ágil da Z.ai via Magnitude — forte em agentes, diffs e código multilíngue.".into(),
            reason: "Com 3B ativos por token e arquitetura MoE enxuta, roda distribuído entre VRAM e RAM no Magnitude superando modelos densos de 8–14B em tarefas agênticas.".into(),
            tradeoff: "Requer Magnitude (:10100) e ~6–10 GB de RAM livre além da VRAM.".into(),
            install_method: "magnitude".into(),
            source_ref: "glm-4.7-flash".into(),
            hf_repo: Some("zai-org/GLM-4.7-Flash".into()),
            size_gb: 17.7,
            kv_cache_gb: 1.4,
            min_vram_gb: 8.0,
            ideal_vram_gb: 16.0,
            min_ram_gb: 24.0,
            best_for: vec!["coding".into(), "balanced".into()],
            speed_hint: "~24–48 tok/s via Magnitude".into(),
            highlights: vec!["3B ativos / 30B total".into(), "MIT".into(), "VRAM + RAM".into()],
            code_score: 89,
            agent_score: 89,
            reasoning_score: 86,
            tool_score: 90,
            benchmarks: vec![
                bm("Agentes", "SWE-bench Verified", 59.2, "59.2%"),
                bm("Código", "LiveCodeBench", 68.5, "68.5%"),
                bm("Ferramentas", "BFCL", 80.5, "80.5%"),
            ],
        },
        ModelSpec {
            id: "gemma4-26b-a4b-magnitude".into(),
            name: "Gemma 4 26B-A4B (MoE · Magnitude)".into(),
            family: "Gemma".into(),
            architecture: "Sparse MoE (4B ativos / 26B total)".into(),
            params_label: "26B (4B ativos)".into(),
            context_k: 256,
            license: "Apache 2.0".into(),
            tier: "specialist".into(),
            tagline: "MoE do Google com 256K de contexto via Magnitude — ótimo para UI e raciocínio.".into(),
            reason: "Apenas 4B ativos por token dão velocidade alta em 16 GB VRAM + RAM, com excelente qualidade em TypeScript/React, explicações e planejamento.".into(),
            tradeoff: "Requer Magnitude (:10100); em tarefas puramente de diff curto o Qwen3-Coder costuma vencer.".into(),
            install_method: "magnitude".into(),
            source_ref: "gemma-4-26b-a4b".into(),
            hf_repo: Some("google/gemma-4-26B-A4B-it".into()),
            size_gb: 17.4,
            kv_cache_gb: 1.5,
            min_vram_gb: 8.0,
            ideal_vram_gb: 16.0,
            min_ram_gb: 24.0,
            best_for: vec!["balanced".into(), "reasoning".into(), "coding".into()],
            speed_hint: "~26–50 tok/s via Magnitude".into(),
            highlights: vec!["4B ativos / 26B total".into(), "256K ctx".into(), "Google Apache 2.0".into()],
            code_score: 86,
            agent_score: 84,
            reasoning_score: 88,
            tool_score: 86,
            benchmarks: vec![
                bm("Código", "LiveCodeBench", 66.0, "66.0%"),
                bm("Raciocínio", "GPQA Diamond", 74.0, "74.0%"),
                bm("Ferramentas", "BFCL", 78.0, "78.0%"),
            ],
        },
        ModelSpec {
            id: "qwen4-35b-a3b-magnitude".into(),
            name: "Qwen4 35B-A3B (MoE · Magnitude)".into(),
            family: "Qwen".into(),
            architecture: "Sparse MoE (3B ativos / 35B total)".into(),
            params_label: "35B (3B ativos)".into(),
            context_k: 256,
            license: "Apache 2.0".into(),
            tier: "specialist".into(),
            tagline: "MoE de nova geração verificado no Magnitude (14 GB VRAM + DFlash2) — substitui o GPT-OSS (não suportado).".into(),
            reason: "Com 3B ativos por token e decodificação especulativa DFlash2, o Qwen4 35B-A3B IQ2 roda 100% em GPUs de 16 GB VRAM via Magnitude com salto forte em código e raciocínio.".into(),
            tradeoff: "Requer Magnitude (:10100); download completo ~36.8 GB (armazenado no store local do Magnitude).".into(),
            install_method: "magnitude".into(),
            source_ref: "hf:ISTA-DASLab/Qwen4-35B-A3B-GSQ-RCO-GGUF/Qwen4-35B-A3B-GSQ-RCO-IQ2_S-00001-of-00002.gguf".into(),
            hf_repo: Some("ISTA-DASLab/Qwen4-35B-A3B-GSQ-RCO-GGUF".into()),
            size_gb: 14.0,
            kv_cache_gb: 1.4,
            min_vram_gb: 10.0,
            ideal_vram_gb: 16.0,
            min_ram_gb: 24.0,
            best_for: vec!["coding".into(), "reasoning".into(), "balanced".into()],
            speed_hint: "~3.6 tok/s est. (DFlash2)".into(),
            highlights: vec!["3B ativos / 35B total".into(), "DFlash2 especulativo".into(), "Verificado Magnitude".into()],
            code_score: 92,
            agent_score: 90,
            reasoning_score: 91,
            tool_score: 91,
            benchmarks: vec![
                bm("Agentes", "DeepSWE", 61.8, "61.8%"),
                bm("Código", "LiveCodeBench v6", 76.0, "76.0%"),
                bm("Ferramentas", "BFCL v4", 80.0, "80.0%"),
            ],
        },
        ModelSpec {
            id: "qwen3-next-80b-a3b-magnitude".into(),
            name: "Qwen3-Next 80B-A3B (MoE · Magnitude NVMe)".into(),
            family: "Qwen".into(),
            architecture: "Sparse MoE Tiered (VRAM + RAM + NVMe)".into(),
            params_label: "80B (3B ativos)".into(),
            context_k: 256,
            license: "Apache 2.0".into(),
            tier: "specialist".into(),
            tagline: "Capacidade máxima local: 80B MoE com prefetch preditivo de experts via VRAM → RAM → NVMe.".into(),
            reason: "Expande a fronteira local para tarefas L2/L3 complexas quando você prefere máxima inteligência local em vez de gastar cota paga.".into(),
            tradeoff: "Requer Magnitude (:10100), 32 GB+ RAM e SSD NVMe rápido; mais lento que modelos 100% VRAM.".into(),
            install_method: "magnitude".into(),
            source_ref: "qwen3-next-80b-a3b".into(),
            hf_repo: Some("Qwen/Qwen3-Next-80B-A3B-Instruct".into()),
            size_gb: 46.0,
            kv_cache_gb: 2.0,
            min_vram_gb: 12.0,
            ideal_vram_gb: 16.0,
            min_ram_gb: 32.0,
            best_for: vec!["reasoning".into(), "coding".into(), "balanced".into()],
            speed_hint: "~10–25 tok/s via Magnitude NVMe".into(),
            highlights: vec!["80B MoE local".into(), "VRAM → RAM → NVMe".into(), "Máxima capacidade".into()],
            code_score: 94,
            agent_score: 93,
            reasoning_score: 95,
            tool_score: 93,
            benchmarks: vec![
                bm("Agentes", "SWE-bench Verified", 71.0, "71.0%"),
                bm("Código", "LiveCodeBench", 78.5, "78.5%"),
                bm("Ferramentas", "BFCL", 85.0, "85.0%"),
                bm("Raciocínio", "GPQA Diamond", 84.0, "84.0%"),
            ],
        },
    ]
}

/// Honest GPU + KV-Cache + OS VRAM overhead physics math.
pub fn compute_vram_fit(
    effective_vram_gb: f32,
    usable_vram_gb: f32,
    ram_gb: f32,
    size_gb: f32,
    kv_cache_gb: f32,
    min_vram_gb: f32,
) -> (String, String, String, f32, f32, f32, i32) {
    let total_needed = round1(size_gb + kv_cache_gb);
    let headroom = round1(usable_vram_gb - total_needed);
    let spill = round1((total_needed - usable_vram_gb).max(0.0));

    // CPU-only / Laptop with no dedicated GPU
    if effective_vram_gb < 1.0 {
        if min_vram_gb == 0.0 && ram_gb >= size_gb + 5.0 {
            return (
                "ideal".into(),
                "Ideal p/ notebook".into(),
                format!("{size_gb:.1} GB em CPU/RAM ({ram_gb:.0} GB disponíveis)"),
                total_needed,
                size_gb,
                0.0,
                38,
            );
        }
        if ram_gb >= size_gb + 8.0 && size_gb <= 9.0 {
            return (
                "tight".into(),
                "Roda em CPU (lento)".into(),
                format!("{size_gb:.1} GB só em CPU/RAM — resposta mais lenta sem GPU"),
                total_needed,
                size_gb,
                0.0,
                14,
            );
        }
        return (
            "too_heavy".into(),
            "Exige GPU dedicada".into(),
            format!("Precisa de ~{total_needed:.1} GB de VRAM para rodar com fluidez"),
            total_needed,
            total_needed,
            0.0,
            -55,
        );
    }

    if spill <= 0.0 && headroom >= 2.8 {
        (
            "ideal".into(),
            "100% GPU · Folga".into(),
            format!(
                "{size_gb:.1} GB + {kv_cache_gb:.1} GB ctx = {total_needed:.1} GB → 100% VRAM ({headroom:.1} GB livres)"
            ),
            total_needed,
            0.0,
            headroom,
            46,
        )
    } else if spill <= 0.0 {
        (
            "good".into(),
            "100% GPU · Justo".into(),
            format!(
                "{size_gb:.1} GB + {kv_cache_gb:.1} GB ctx = {total_needed:.1} GB → cabe 100% na GPU ({headroom:.1} GB margem)"
            ),
            total_needed,
            0.0,
            headroom,
            34,
        )
    } else if spill <= 2.2 && ram_gb >= spill + 10.0 {
        (
            "good".into(),
            "GPU cheia (ctx curto)".into(),
            format!(
                "Pesos {size_gb:.1} GB cabem na GPU; contexto longo usa ~{spill:.1} GB da RAM"
            ),
            total_needed,
            spill,
            0.0,
            26,
        )
    } else if ram_gb >= spill + 12.0 && size_gb <= effective_vram_gb + 12.0 {
        (
            "tight".into(),
            "GPU + RAM (híbrido)".into(),
            format!(
                "{size_gb:.1} GB + {kv_cache_gb:.1} GB ctx → ~{spill:.1} GB vão p/ RAM (velocidade cai)"
            ),
            total_needed,
            spill,
            0.0,
            8,
        )
    } else {
        (
            "too_heavy".into(),
            "Acima da sua GPU".into(),
            format!(
                "Exige {total_needed:.1} GB (sua GPU útil tem {usable_vram_gb:.1} GB → faltam {spill:.1} GB)"
            ),
            total_needed,
            spill,
            0.0,
            -55,
        )
    }
}

fn round1(v: f32) -> f32 {
    (v * 10.0).round() / 10.0
}

pub fn recommend_for_hardware(
    hw: &HardwareProfile,
    use_case: &str,
    installed_ollama: &[String],
    active_model: &str,
    qwen4_fable_present: bool,
) -> CatalogResponse {
    recommend_for_hardware_with_backends(
        hw,
        use_case,
        installed_ollama,
        &[],
        active_model,
        qwen4_fable_present,
    )
}

/// H-05: Backend-qualified catalog recommendation keeping Ollama and Magnitude model inventories
/// strictly separated so a model installed on one backend NEVER marks the other backend as installed!
pub fn recommend_for_hardware_with_backends(
    hw: &HardwareProfile,
    use_case: &str,
    installed_ollama: &[String],
    installed_magnitude: &[String],
    active_model: &str,
    qwen4_fable_present: bool,
) -> CatalogResponse {
    let targets: Vec<(&str, &str)> = if active_model.trim().is_empty() {
        vec![]
    } else {
        vec![("", active_model)]
    };
    recommend_for_hardware_with_backend_identity(
        hw,
        use_case,
        installed_ollama,
        installed_magnitude,
        &targets,
        qwen4_fable_present,
    )
}

/// N-M01: Backend-identity-aware catalog recommendation computing `active` from BOTH backend
/// identity AND model name so an LM Studio model sharing a Magnitude catalog `source_ref` NEVER
/// falsely marks the Magnitude catalog card as active (and never hides its activation button)!
pub fn recommend_for_hardware_with_backend_identity(
    hw: &HardwareProfile,
    use_case: &str,
    installed_ollama: &[String],
    installed_magnitude: &[String],
    active_targets: &[(&str, &str)],
    qwen4_fable_present: bool,
) -> CatalogResponse {
    let ep_targets: Vec<(&str, &str, &str)> = active_targets
        .iter()
        .map(|(b, m)| (*b, "", *m))
        .collect();
    recommend_for_hardware_with_endpoint_identity(
        hw,
        use_case,
        installed_ollama,
        installed_magnitude,
        &ep_targets,
        "http://127.0.0.1:11434/v1",
        "http://127.0.0.1:10100/inference/v1",
        qwen4_fable_present,
    )
}

/// F-H02: Endpoint-identity-aware catalog recommendation carrying canonical `target_endpoint`
/// per card and requiring BOTH backend AND canonical case-sensitive endpoint match for `active`!
#[allow(clippy::too_many_arguments)]
pub fn recommend_for_hardware_with_endpoint_identity(
    hw: &HardwareProfile,
    use_case: &str,
    installed_ollama: &[String],
    installed_magnitude: &[String],
    active_targets: &[(&str, &str, &str)],
    target_ollama_endpoint: &str,
    target_magnitude_endpoint: &str,
    qwen4_fable_present: bool,
) -> CatalogResponse {
    let normalized_use = match use_case {
        "for_you" | "balanced" | "fast" | "reasoning" | "gems" | "coding" => use_case,
        _ => "for_you",
    };

    let ram_gb = (hw.ram_total_mb as f32) / 1024.0;
    let is_apple_silicon = hw.os == "macos" && hw.arch == "aarch64";
    let effective_vram_gb = if let Some(ref g) = hw.gpu {
        (g.vram_total_mb as f32) / 1024.0
    } else if is_apple_silicon {
        ram_gb * 0.72
    } else {
        0.0
    };
    // Honest OS + Desktop compositor overhead (~1.3 GB on Windows/Linux GPU)
    let usable_vram_gb = if effective_vram_gb >= 4.0 {
        round1((effective_vram_gb - 1.3).max(0.0))
    } else {
        round1(effective_vram_gb)
    };

    let gpu_name = hw
        .gpu
        .as_ref()
        .map(|g| g.name.clone())
        .unwrap_or_else(|| {
            if is_apple_silicon {
                "Apple Silicon Unified".into()
            } else {
                "Sem GPU dedicada".into()
            }
        });

    let tier_label = if effective_vram_gb >= 22.0 {
        format!("{gpu_name} · {:.0} GB VRAM · {:.0} GB RAM", effective_vram_gb, ram_gb)
    } else if effective_vram_gb >= 14.5 {
        format!("{gpu_name} · {:.0} GB VRAM ({usable_vram_gb:.1} GB úteis) · {:.0} GB RAM", effective_vram_gb, ram_gb)
    } else if effective_vram_gb >= 7.5 {
        format!("{gpu_name} · {:.0} GB VRAM · {:.0} GB RAM", effective_vram_gb, ram_gb)
    } else {
        format!("Notebook / CPU · {:.0} GB RAM", ram_gb)
    };

    let (advisor_headline_pt, advisor_detail_pt) = if effective_vram_gb >= 22.0 {
        (
            "Sua GPU de 24 GB+ aguenta a elite local 100% em VRAM".to_string(),
            "Você roda Qwen 3.5 27B, GLM-4.7 Flash e Devstral Small 2 sem encostar na RAM. Para máxima economia com 3 IAs em paralelo, Qwen 2.5 Coder 14B ou Cogito 14B deixam >12 GB livres.".to_string(),
        )
    } else if effective_vram_gb >= 14.5 {
        (
            format!(
                "Faixa ouro de {:.0} GB VRAM: modelos de 6–10 GB rodam 100% na GPU com 0 spill",
                effective_vram_gb
            ),
            "Com 3 IAs + IDE abertos, Qwen 2.5 Coder 14B (8.4 GB), Cogito 14B (8.4 GB) e Qwen 3.5 9B (6.1 GB) nunca travam sua RAM. Quando quiser máximo poder em agentes SWE, Devstral Small 2 (14.1 GB · 68% SWE) é o teto real da placa.".to_string(),
        )
    } else if effective_vram_gb >= 7.5 {
        (
            format!("Faixa de {:.0} GB VRAM: foque em modelos cirúrgicos de 4–6.5 GB", effective_vram_gb),
            "Qwen 3.5 9B (6.1 GB · 51% SWE) e as joias RNJ-1 (4.8 GB) e Granite 4 Tiny-H Mamba-2 (3.9 GB) cabem inteiros na GPU com velocidade altíssima.".to_string(),
        )
    } else {
        (
            "Modo leve p/ notebook sem GPU dedicada".to_string(),
            "Granite 4 Tiny-H (3.9 GB Mamba-2), OLMo 3 7B (4.2 GB) e Gemma 4 E4B (6.1 GB) entregam respostas rápidas sem sufocar a memória do sistema.".to_string(),
        )
    };

    let mut scored: Vec<(i32, ModelRecommendation)> = all_models()
        .into_iter()
        .map(|m| {
            let is_magnitude_spec = m.install_method == "magnitude";
            let (fit, fit_label, fit_detail_pt, total_needed, spill, headroom, fit_score, placement) =
                if is_magnitude_spec {
                    let total_needed = round1(m.size_gb + m.kv_cache_gb);
                    let headroom = round1((usable_vram_gb - total_needed).max(0.0));
                    let spill = round1((total_needed - usable_vram_gb).max(0.0));
                    if spill <= 0.0 {
                        // C2-M03: Align catalog placement with runtime `config::estimated_model_placement` —
                        // Magnitude MoEs keep conservative tiered `VramRam` classification until runtime
                        // zero-spill telemetry is confirmed!
                        (
                            "ideal".to_string(),
                            "VRAM + RAM (Magnitude)".to_string(),
                            format!(
                                "{:.1} GB + {:.1} GB ctx com folga na GPU ({:.1} GB) + tiering dinâmico Magnitude",
                                m.size_gb, m.kv_cache_gb, headroom
                            ),
                            total_needed,
                            0.0,
                            headroom,
                            40,
                            crate::config::ModelPlacement::VramRam,
                        )
                    } else if effective_vram_gb >= m.min_vram_gb && (ram_gb + 1.5) >= m.min_ram_gb {
                        // Allow 1.5 GB OS reservation tolerance so a 32 GB RAM Windows PC (~31.2 GB reported)
                        // cleanly qualifies for `min_ram_gb: 32.0` NVMe-tiered MoE models!
                        let uses_nvme = spill > (ram_gb * 0.55);
                        if uses_nvme {
                            (
                                "tight".to_string(),
                                "VRAM + RAM + NVMe".to_string(),
                                format!(
                                    "Magnitude faz tiering de {:.1} GB entre GPU ({:.0} GB), RAM ({:.0} GB) e SSD NVMe",
                                    total_needed, effective_vram_gb, ram_gb
                                ),
                                total_needed,
                                round1(spill.min(ram_gb * 0.5)),
                                0.0,
                                18,
                                crate::config::ModelPlacement::VramRamNvme,
                            )
                        } else {
                            (
                                "good".to_string(),
                                "VRAM + RAM (Magnitude)".to_string(),
                                format!(
                                    "Magnitude distribui {:.1} GB ativos na GPU + ~{:.1} GB de experts MoE em RAM",
                                    usable_vram_gb, spill
                                ),
                                total_needed,
                                spill,
                                0.0,
                                26,
                                crate::config::ModelPlacement::VramRam,
                            )
                        }
                    } else {
                        (
                            "too_heavy".to_string(),
                            "Exige mais VRAM/RAM".to_string(),
                            format!(
                                "Requer >= {:.0} GB VRAM e >= {:.0} GB RAM para tiering Magnitude",
                                m.min_vram_gb, m.min_ram_gb
                            ),
                            total_needed,
                            spill,
                            0.0,
                            -45,
                            crate::config::ModelPlacement::VramRamNvme,
                        )
                    }
                } else {
                    let (f, fl, fd, tn, sp, hr, fs) = compute_vram_fit(
                        effective_vram_gb,
                        usable_vram_gb,
                        ram_gb,
                        m.size_gb,
                        m.kv_cache_gb,
                        m.min_vram_gb,
                    );
                    let pl = if sp <= 0.0 && effective_vram_gb >= 1.0 {
                        crate::config::ModelPlacement::VramOnly
                    } else {
                        crate::config::ModelPlacement::VramRam
                    };
                    (f, fl, fd, tn, sp, hr, fs, pl)
                };
            let recommended_backend = if is_magnitude_spec {
                "magnitude".to_string()
            } else if m.install_method == "ollama" {
                "ollama".to_string()
            } else {
                "llama-server".to_string()
            };

            let use_score = if let Some(pos) = m.best_for.iter().position(|u| u == normalized_use) {
                if pos == 0 { 44 } else { 28 }
            } else {
                4
            };

            let gem_bonus = if normalized_use == "gems" && m.tier == "hidden_gem" {
                32
            } else if m.tier == "hidden_gem" {
                4
            } else {
                0
            };

            let domain_quality: i32 = match normalized_use {
                "coding" => ((m.code_score as i32 * 5 + m.agent_score as i32 * 5) / 10) / 2,
                "reasoning" => ((m.reasoning_score as i32 * 7 + m.code_score as i32 * 3) / 10) / 2,
                "fast" => {
                    let lightness = ((20.0 - m.size_gb).max(0.0) * 2.2) as i32;
                    lightness + (m.tool_score as i32 / 5)
                }
                "gems" => ((m.code_score as i32 + m.reasoning_score as i32 + m.tool_score as i32) / 3) / 2,
                _ => ((m.code_score as i32 + m.reasoning_score as i32 + m.tool_score as i32) / 3) / 2,
            };

            let friction_bonus = if m.install_method == "ollama" { 8 } else { 0 };

            let installed_tag = if m.install_method == "ollama" {
                resolve_catalog_installed_ollama_tag(installed_ollama, &m.source_ref)
            } else if m.install_method == "magnitude" {
                installed_magnitude
                    .iter()
                    .find(|im| im.eq_ignore_ascii_case(&m.source_ref))
                    .cloned()
            } else if m.install_method == "llama_server_qwen4" && qwen4_fable_present {
                Some("qwen4-fable5".to_string())
            } else {
                None
            };
            let installed = if m.install_method == "ollama" {
                installed_tag.is_some()
                    || installed_ollama.iter().any(|im| {
                        im.eq_ignore_ascii_case(&m.source_ref)
                            || im.to_ascii_lowercase().starts_with(&format!("{}:", m.source_ref.to_ascii_lowercase()))
                    })
            } else if m.install_method == "magnitude" {
                installed_tag.is_some()
            } else {
                qwen4_fable_present
            };

            let expected_backend = match m.install_method.as_str() {
                "magnitude" => "magnitude",
                "llama_server_qwen4" => "llama-server",
                _ => "ollama",
            };
            let card_target_endpoint = match m.install_method.as_str() {
                "magnitude" => target_magnitude_endpoint.to_string(),
                "llama_server_qwen4" => "http://127.0.0.1:8080/v1".to_string(),
                _ => target_ollama_endpoint.to_string(),
            };
            let active = active_targets.iter().any(|(act_backend, act_endpoint, act_model)| {
                let am = act_model.trim();
                if am.is_empty() {
                    return false;
                }
                let backend_ok = act_backend.trim().is_empty()
                    || act_backend.eq_ignore_ascii_case(expected_backend)
                    || (expected_backend == "llama-server"
                        && act_backend.eq_ignore_ascii_case("llama_server_qwen4"));
                if !backend_ok {
                    return false;
                }
                // F-H02: When canonical endpoint identity is provided, require case-sensitive endpoint match
                // so a model active on `/Team/v1` never marks the root `:11434/v1` card active!
                let ae = act_endpoint.trim();
                if !ae.is_empty()
                    && !crate::config::LocalEngineConfig::endpoints_equal(ae, &card_target_endpoint)
                {
                    return false;
                }
                am.eq_ignore_ascii_case(&m.source_ref)
                    || am
                        .to_ascii_lowercase()
                        .starts_with(&format!("{}:", m.source_ref.to_ascii_lowercase()))
                    || (m.id == "qwen4-fable5" && am.to_ascii_lowercase().contains("fable-5"))
            });

            // Honest efficiency score on THIS machine (0..100)
            let eff_raw = if fit == "ideal" {
                78.0 + ((16.0 - m.size_gb).max(0.0) * 1.4) + (if m.architecture.contains("Mamba") { 6.0 } else { 0.0 })
            } else if fit == "good" {
                68.0 + ((18.0 - m.size_gb).max(0.0) * 0.8)
            } else if fit == "tight" {
                42.0 - (spill * 2.5)
            } else {
                18.0
            };
            let efficiency = eff_raw.clamp(12.0, 99.0).round() as u8;

            let overall_raw = match normalized_use {
                "coding" => {
                    m.code_score as f32 * 0.34
                        + m.agent_score as f32 * 0.34
                        + m.tool_score as f32 * 0.14
                        + efficiency as f32 * 0.18
                }
                "reasoning" => {
                    m.reasoning_score as f32 * 0.50
                        + m.code_score as f32 * 0.25
                        + efficiency as f32 * 0.25
                }
                "fast" => {
                    efficiency as f32 * 0.50
                        + m.code_score as f32 * 0.25
                        + m.tool_score as f32 * 0.25
                }
                _ => {
                    m.code_score as f32 * 0.28
                        + m.reasoning_score as f32 * 0.26
                        + m.tool_score as f32 * 0.20
                        + efficiency as f32 * 0.26
                }
            };
            let overall = if fit == "too_heavy" {
                (overall_raw * 0.55).round().clamp(15.0, 58.0) as u8
            } else if fit == "tight" {
                (overall_raw * 0.82).round().clamp(30.0, 82.0) as u8
            } else {
                overall_raw.round().clamp(35.0, 99.0) as u8
            };

            let why_for_you_pt = if fit == "ideal" && m.tier == "hidden_gem" {
                format!("Joia fora do radar que cabe 100% na sua GPU ({headroom:.1} GB livres) sem pesar na RAM.")
            } else if fit == "ideal" {
                format!("Roda 100% em VRAM com {headroom:.1} GB de folga — ideal mesmo com 3 IAs e IDE abertos.")
            } else if fit == "good" {
                format!("Aproveita quase 100% da sua placa de vídeo para máxima inteligência local.")
            } else if fit == "tight" {
                format!("Excede sua VRAM em ~{spill:.1} GB (modo híbrido com RAM) — use só se priorizar qualidade sobre velocidade.")
            } else {
                format!("Requer ~{total_needed:.1} GB de VRAM; indicado para placas de 24–48 GB ou Mac com memória unificada.")
            };

            let total_score = fit_score + use_score + gem_bonus + domain_quality + friction_bonus;
            (
                total_score,
                ModelRecommendation {
                    id: m.id,
                    name: m.name,
                    family: m.family,
                    architecture: m.architecture,
                    params_label: m.params_label,
                    context_k: m.context_k,
                    license: m.license,
                    tier: m.tier,
                    tagline: m.tagline,
                    reason: m.reason,
                    tradeoff: m.tradeoff,
                    install_method: m.install_method,
                    source_ref: m.source_ref,
                    hf_repo: m.hf_repo,
                    size_gb: m.size_gb,
                    kv_cache_gb: m.kv_cache_gb,
                    total_vram_needed_gb: total_needed,
                    ram_spill_gb: spill,
                    vram_headroom_gb: headroom,
                    speed_hint: m.speed_hint,
                    highlights: m.highlights,
                    best_for: m.best_for,
                    scores: ModelAxisScores {
                        code: m.code_score,
                        agents: m.agent_score,
                        reasoning: m.reasoning_score,
                        efficiency,
                        overall,
                    },
                    benchmarks: m.benchmarks,
                    live_intel: None,
                    local_perf: None,
                    profile_match: overall,
                    profile_reasons_pt: Vec::new(),
                    arena_perf: None,
                    fit,
                    fit_label,
                    fit_detail_pt,
                    why_for_you_pt,
                    placement,
                    recommended_backend,
                    target_endpoint: Some(card_target_endpoint),
                    recommended: false,
                    already_installed: installed,
                    installed_tag,
                    active,
                    magnitude_assessed: None,
                    speculative_method: None,
                    estimated_tps: None,
                    residency_mode: None,
                },
            )
        })
        .collect();

    scored.sort_by(|a, b| b.0.cmp(&a.0));

    let mut models: Vec<ModelRecommendation> = scored.into_iter().map(|(_, m)| m).collect();
    if let Some(best) = models.iter_mut().find(|m| m.fit == "ideal" || m.fit == "good") {
        best.recommended = true;
    } else if let Some(best) = models.iter_mut().find(|m| m.fit != "too_heavy") {
        best.recommended = true;
    }

    CatalogResponse {
        use_case: normalized_use.to_string(),
        hardware_tier_label: tier_label,
        effective_vram_gb: round1(effective_vram_gb),
        usable_vram_gb,
        ram_gb: round1(ram_gb),
        advisor_headline_pt,
        advisor_detail_pt,
        active_sources: vec!["Catálogo Verificado".into()],
        aa_key_configured: false,
        intel_updated_at: None,
        profile: None,
        local_duo: None,
        ai_squad: Vec::new(),
        next_tip_pt: None,
        models,
        hf_gems: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::GpuInfo;

    #[test]
    fn picks_100pct_vram_coder_for_16gb_and_lightweight_for_cpu_laptop() {
        let desktop = HardwareProfile {
            os: "windows".into(),
            arch: "x86_64".into(),
            cpu_brand: "Ryzen 7".into(),
            cpu_cores: 16,
            ram_total_mb: 32768,
            ram_available_mb: 24000,
            equinox_rss_mb: 24.0,
            gpu: Some(GpuInfo {
                name: "RTX 4080 SUPER".into(),
                vram_total_mb: 16376,
                vram_used_mb: 1600,
                vram_free_mb: 14776,
                utilization_pct: 5,
            }),
            recommended_quant: String::new(),
            recommended_note: String::new(),
        };
        let rec = recommend_for_hardware(&desktop, "coding", &[], "", false);
        let top = rec.models.iter().find(|m| m.recommended).unwrap();
        // On honest 16 GB VRAM physics, top coding pick MUST fit cleanly in GPU (never 34.4 GB qwen4!)
        assert!(top.fit == "ideal" || top.fit == "good");
        assert!(top.size_gb <= 14.5);
        assert!(!top.benchmarks.is_empty());

        let qwen4 = rec.models.iter().find(|m| m.id == "qwen4").unwrap();
        assert_eq!(qwen4.fit, "too_heavy");

        let gems = recommend_for_hardware(&desktop, "gems", &[], "", false);
        let top_gem = gems.models.iter().find(|m| m.recommended).unwrap();
        assert_eq!(top_gem.tier, "hidden_gem");

        let laptop = HardwareProfile {
            gpu: None,
            ram_total_mb: 16384,
            ..desktop.clone()
        };
        let rec_lap = recommend_for_hardware(&laptop, "coding", &[], "", false);
        let top_lap = rec_lap.models.iter().find(|m| m.recommended).unwrap();
        assert_eq!(top_lap.id, "gemma4:e4b");

        // H-05: An Ollama model sharing a Magnitude model's `source_ref` MUST NOT mark Magnitude installed!
        let sep = recommend_for_hardware_with_backends(
            &desktop,
            "coding",
            &["qwen3-coder-30b-a3b".into()],
            &[],
            "",
            false,
        );
        let mag_entry = sep
            .models
            .iter()
            .find(|m| m.install_method == "magnitude" && m.source_ref == "qwen3-coder-30b-a3b")
            .unwrap();
        assert!(!mag_entry.already_installed, "H-05: Ollama inventory MUST NOT mark Magnitude catalog entries installed!");
        let sep_mag = recommend_for_hardware_with_backends(
            &desktop,
            "coding",
            &[],
            &["qwen3-coder-30b-a3b".into()],
            "",
            false,
        );
        let mag_entry2 = sep_mag
            .models
            .iter()
            .find(|m| m.install_method == "magnitude" && m.source_ref == "qwen3-coder-30b-a3b")
            .unwrap();
        assert!(mag_entry2.already_installed, "H-05: Magnitude inventory MUST mark matching Magnitude entry installed!");

        // C13-H01: Exact installed tag resolution (prefers exact, then :latest, then sole prefix match; None on ambiguity).
        assert_eq!(
            resolve_catalog_installed_ollama_tag(&["rnj-1:latest".into()], "rnj-1").as_deref(),
            Some("rnj-1:latest")
        );
        assert_eq!(
            resolve_catalog_installed_ollama_tag(&["rnj-1:custom".into()], "rnj-1").as_deref(),
            Some("rnj-1:custom")
        );
        assert_eq!(
            resolve_catalog_installed_ollama_tag(&["rnj-1:a".into(), "rnj-1:b".into()], "rnj-1"),
            None
        );
        let rnj_rec = recommend_for_hardware_with_backends(
            &desktop,
            "gems",
            &["rnj-1:latest".into()],
            &[],
            "",
            false,
        );
        let rnj = rnj_rec.models.iter().find(|m| m.id == "rnj-1").unwrap();
        assert_eq!(rnj.installed_tag.as_deref(), Some("rnj-1:latest"));

        // Track 2: On 16 GB VRAM + 31.2 GB RAM (32 GB physical Windows PC), ALL 5 Magnitude MoE models
        // appear and NONE (including 80B NVMe) are falsely blocked as `too_heavy`.
        let win32 = HardwareProfile {
            ram_total_mb: 31948,
            ..desktop.clone()
        };
        let win32_rec = recommend_for_hardware_with_backends(&win32, "for_you", &[], &[], "", false);
        let mag_models: Vec<_> = win32_rec
            .models
            .iter()
            .filter(|m| m.install_method == "magnitude")
            .collect();
        assert_eq!(mag_models.len(), 5, "Expected 5 curated Magnitude MoE models");
        for mm in &mag_models {
            assert_ne!(mm.fit, "too_heavy", "Magnitude model {} should fit 16GB VRAM + 31.2GB RAM", mm.id);
        }
        let mag80 = mag_models.iter().find(|m| m.id == "qwen3-next-80b-a3b-magnitude").unwrap();
        assert_eq!(mag80.fit, "tight");
        assert_eq!(mag80.placement, crate::config::ModelPlacement::VramRamNvme);
    }

    #[test]
    fn r3_apply_live_magnitude_recommendations_enriches_and_filters() {
        let hw = crate::config::HardwareProfile {
            os: "windows".into(),
            arch: "x86_64".into(),
            cpu_brand: "AMD Ryzen 7 7800X3D".into(),
            cpu_cores: 16,
            ram_total_mb: 32_768,
            ram_available_mb: 20_000,
            equinox_rss_mb: 120.0,
            gpu: Some(crate::config::GpuInfo {
                name: "NVIDIA GeForce RTX 4080 SUPER".into(),
                vram_total_mb: 16_384,
                vram_used_mb: 3_384,
                vram_free_mb: 13_000,
                utilization_pct: 5,
            }),
            recommended_quant: "Q4_K_M".into(),
            recommended_note: String::new(),
        };
        let mut resp = recommend_for_hardware_with_endpoint_identity(
            &hw,
            "magnitude",
            &[],
            &[],
            &[],
            "http://127.0.0.1:11434/v1",
            "http://127.0.0.1:10100/inference/v1",
            false,
        );
        let live = vec![
            crate::config::MagnitudeRecommendedModel {
                base: "qwen4-35b-a3b".into(),
                model_id: "hf:ISTA-DASLab/Qwen4-35B-A3B-IQ2_S.gguf".into(),
                display_name: "Qwen4 35B-A3B".into(),
                variant_label: "IQ2".into(),
                meets_target: false,
                is_moe: true,
                params_b: Some(35.0),
                active_b: Some(3.0),
                intelligence: Some(48),
                speculative_method: Some("DFlash2".into()),
                residency_tag: Some("Resident".into()),
                storage_gb: Some(36.8),
                required_ram_gb: Some(5.9),
                estimated_tps: Some(3.6),
                context_k: 128,
            },
            crate::config::MagnitudeRecommendedModel {
                base: "nemotron-3.5-bolt-e4b".into(),
                model_id: "hf:nvidia/Nemotron-3.5-Bolt-E4B-Q4_K_M.gguf".into(),
                display_name: "Nemotron 3.5 Bolt E4B".into(),
                variant_label: "Q4".into(),
                meets_target: true,
                is_moe: false,
                params_b: Some(7.5),
                active_b: None,
                intelligence: Some(16),
                speculative_method: Some("DFlash".into()),
                residency_tag: Some("Resident".into()),
                storage_gb: Some(7.9),
                required_ram_gb: Some(1.9),
                estimated_tps: Some(13.7),
                context_k: 64,
            },
            crate::config::MagnitudeRecommendedModel {
                base: "qwen3.8-flash-next".into(),
                model_id: "hf:ISTA-DASLab/Qwen3.8-Flash-Next-Q2_0.gguf".into(),
                display_name: "Qwen3.8 Flash Next".into(),
                variant_label: "Q2".into(),
                meets_target: false,
                is_moe: true,
                params_b: Some(180.0),
                active_b: Some(6.0),
                intelligence: Some(53),
                speculative_method: Some("MTP".into()),
                residency_tag: Some("Streamed".into()),
                storage_gb: Some(70.1),
                required_ram_gb: Some(6.9),
                estimated_tps: Some(3.5),
                context_k: 256,
            },
            crate::config::MagnitudeRecommendedModel {
                base: "deepseek-v4.1-flash".into(),
                model_id: "hf:magnitudedev/DeepSeek-V4.1-Flash.gguf".into(),
                display_name: "DeepSeek V4.1 Flash".into(),
                variant_label: "IQ2".into(),
                meets_target: false,
                is_moe: true,
                params_b: Some(552.0),
                active_b: Some(16.0),
                intelligence: Some(67),
                speculative_method: Some("DSpark".into()),
                residency_tag: Some("Streamed".into()),
                storage_gb: Some(283.9),
                required_ram_gb: Some(15.7),
                estimated_tps: Some(0.24),
                context_k: 96,
            },
        ];
        apply_live_magnitude_recommendations(
            &mut resp,
            &live,
            &[],
            None,
            "http://127.0.0.1:10100/inference/v1",
        );
        let q4 = resp.models.iter().find(|m| m.id == "qwen4-35b-a3b-magnitude").unwrap();
        assert_eq!(q4.magnitude_assessed, Some(true));
        assert_eq!(q4.speculative_method.as_deref(), Some("DFlash2"));
        assert_eq!(q4.source_ref, "hf:ISTA-DASLab/Qwen4-35B-A3B-IQ2_S.gguf");
        let nem = resp.models.iter().find(|m| m.id == "nemotron-3.5-bolt-e4b-magnitude-live").unwrap();
        assert_eq!(nem.speculative_method.as_deref(), Some("DFlash"));
        assert_eq!(nem.estimated_tps, Some(13.7));
        let q38 = resp.models.iter().find(|m| m.id == "qwen3.8-flash-next-magnitude-live").unwrap();
        assert_eq!(q38.placement, crate::config::ModelPlacement::VramRamNvme);
        assert_eq!(q38.speculative_method.as_deref(), Some("MTP"));
        assert!(
            resp.models.iter().all(|m| !m.id.starts_with("deepseek-v4.1-flash")),
            "R3-MAG: Impractical 0.24 t/s / 283.9 GB model must be filtered out!"
        );
        assert!(resp.active_sources.iter().any(|s| s == "Magnitude Hardware"));
    }
}

/// R3-MAG: Merges live hardware-assessed `magnitude models recommend --json` entries into a
/// `CatalogResponse`, enriching matching curated Magnitude rows with real speculative decoding tags,
/// estimated tok/s & pullable IDs, and appending up to 4 practical PC-verified models.
pub fn apply_live_magnitude_recommendations(
    resp: &mut CatalogResponse,
    live: &[crate::config::MagnitudeRecommendedModel],
    installed_magnitude: &[String],
    active_coder_model: Option<&str>,
    catalog_magnitude_ep: &str,
) {
    if live.is_empty() {
        return;
    }
    let mut matched_bases = std::collections::HashSet::new();
    for item in live {
        let base_l = item.base.trim().to_ascii_lowercase();
        let mut matched_any = false;
        for m in resp.models.iter_mut().filter(|m| m.install_method == "magnitude") {
            let id_match = m.source_ref.eq_ignore_ascii_case(&item.model_id);
            let base_match = m.id.to_ascii_lowercase() == format!("{base_l}-magnitude")
                || m.source_ref.to_ascii_lowercase() == base_l;
            if id_match || base_match {
                matched_any = true;
                m.magnitude_assessed = Some(true);
                m.speculative_method = item.speculative_method.clone();
                m.estimated_tps = item.estimated_tps;
                m.residency_mode = item.residency_tag.clone();
                m.source_ref = item.model_id.clone();
                if let Some(tps) = item.estimated_tps {
                    let suffix = item
                        .speculative_method
                        .as_deref()
                        .or(item.residency_tag.as_deref())
                        .unwrap_or("Magnitude");
                    m.speed_hint = format!("~{tps:.1} tok/s est. ({suffix})");
                }
                if item.residency_tag.as_deref() == Some("Streamed") {
                    m.placement = crate::config::ModelPlacement::VramRamNvme;
                    m.fit_label = "VRAM + RAM + NVMe".to_string();
                }
            }
        }
        if matched_any {
            matched_bases.insert(base_l);
        }
    }

    let mut candidates: Vec<&crate::config::MagnitudeRecommendedModel> = live
        .iter()
        .filter(|it| !matched_bases.contains(&it.base.trim().to_ascii_lowercase()))
        .filter(|it| it.estimated_tps.unwrap_or(0.0) >= 1.5 && it.storage_gb.unwrap_or(0.0) <= 80.0)
        .collect();
    candidates.sort_by(|a, b| {
        b.meets_target
            .cmp(&a.meets_target)
            .then_with(|| b.intelligence.unwrap_or(0).cmp(&a.intelligence.unwrap_or(0)))
            .then_with(|| {
                b.estimated_tps
                    .unwrap_or(0.0)
                    .partial_cmp(&a.estimated_tps.unwrap_or(0.0))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    for item in candidates.into_iter().take(4) {
        let is_streamed = item.residency_tag.as_deref() == Some("Streamed");
        let placement = if is_streamed {
            crate::config::ModelPlacement::VramRamNvme
        } else {
            crate::config::ModelPlacement::VramRam
        };
        let params_label = match (item.is_moe, item.params_b, item.active_b) {
            (true, Some(p), Some(a)) => format!("{p:.0}B ({a:.0}B ativos)"),
            (_, Some(p), _) => format!("{p:.1}B"),
            _ => "Magnitude".to_string(),
        };
        let arch = if item.is_moe {
            if is_streamed {
                "Sparse MoE Streamed (VRAM + RAM + NVMe)".to_string()
            } else {
                "Sparse MoE (VRAM + RAM)".to_string()
            }
        } else {
            "Dense (Magnitude CUDA)".to_string()
        };
        let suffix = item
            .speculative_method
            .as_deref()
            .or(item.residency_tag.as_deref())
            .unwrap_or("Magnitude");
        let tps = item.estimated_tps.unwrap_or(0.0);
        let speed_hint = format!("~{tps:.1} tok/s est. ({suffix})");
        let size_gb = round1(item.storage_gb.unwrap_or(0.0));
        let intel = item.intelligence.unwrap_or(30);
        let code_score = (62u8.saturating_add(intel / 2)).clamp(65, 96);
        let agent_score = (60u8.saturating_add(intel / 2)).clamp(64, 95);
        let reasoning_score = (60u8.saturating_add(intel / 2)).clamp(64, 96);
        let efficiency = if item.meets_target { 94 } else { ((tps * 12.0).round() as u8).clamp(42, 88) };
        let overall = ((code_score as u16 + agent_score as u16 + efficiency as u16) / 3) as u8;
        let already_installed = installed_magnitude
            .iter()
            .any(|m| m.eq_ignore_ascii_case(&item.model_id));
        let active = active_coder_model
            .map(|c| c.eq_ignore_ascii_case(&item.model_id))
            .unwrap_or(false);
        let name = if item.variant_label.is_empty() {
            format!("{} (Magnitude)", item.display_name)
        } else {
            format!("{} {} (Magnitude)", item.display_name, item.variant_label)
        };
        let mut highlights = vec![
            if is_streamed { "Streamed NVMe".to_string() } else { "Resident CUDA".to_string() },
            format!("~{tps:.1} tok/s est."),
        ];
        if let Some(ref sp) = item.speculative_method {
            highlights.push(format!("{sp} especulativo"));
        }
        let ram_note = item
            .required_ram_gb
            .map(|r| format!("~{r:.1} GB RAM"))
            .unwrap_or_else(|| "VRAM + RAM".to_string());
        resp.models.push(ModelRecommendation {
            id: format!("{}-magnitude-live", item.base.trim().to_ascii_lowercase()),
            name,
            family: item.display_name.split_whitespace().next().unwrap_or("Magnitude").to_string(),
            architecture: arch,
            params_label,
            context_k: item.context_k,
            license: "Open weights".to_string(),
            tier: "specialist".to_string(),
            tagline: format!(
                "Avaliado pelo Magnitude no seu PC ({speed_hint} · {ram_note})."
            ),
            reason: format!(
                "Descoberto dinamicamente via `magnitude models recommend` para o seu hardware ({} · {size_gb:.1} GB).",
                if is_streamed { "VRAM + RAM + NVMe" } else { "VRAM + RAM" }
            ),
            tradeoff: "Requer Magnitude (:10100); velocidade estimada pelo próprio motor local.".to_string(),
            install_method: "magnitude".to_string(),
            source_ref: item.model_id.clone(),
            hf_repo: None,
            size_gb,
            kv_cache_gb: 1.0,
            total_vram_needed_gb: size_gb,
            ram_spill_gb: round1(item.required_ram_gb.unwrap_or(0.0)),
            vram_headroom_gb: 0.0,
            speed_hint: speed_hint.clone(),
            highlights,
            best_for: vec!["coding".into(), "balanced".into(), "reasoning".into()],
            scores: ModelAxisScores {
                code: code_score,
                agents: agent_score,
                reasoning: reasoning_score,
                efficiency,
                overall,
            },
            benchmarks: Vec::new(),
            live_intel: None,
            local_perf: None,
            profile_match: overall,
            profile_reasons_pt: Vec::new(),
            arena_perf: None,
            fit: if item.meets_target { "good".to_string() } else { "tight".to_string() },
            fit_label: if is_streamed {
                "VRAM + RAM + NVMe".to_string()
            } else {
                "VRAM + RAM".to_string()
            },
            fit_detail_pt: format!(
                "Verificado pelo Magnitude no seu PC: ~{tps:.1} tok/s, {ram_note}, {} ctx.",
                format!("{}K", item.context_k)
            ),
            why_for_you_pt: format!(
                "Modelo {} verificado pelo Magnitude para sua placa ({speed_hint}).",
                if item.is_moe { "MoE" } else { "denso" }
            ),
            placement,
            recommended_backend: "magnitude".to_string(),
            target_endpoint: Some(catalog_magnitude_ep.to_string()),
            recommended: false,
            already_installed,
            installed_tag: if already_installed { Some(item.model_id.clone()) } else { None },
            active,
            magnitude_assessed: Some(true),
            speculative_method: item.speculative_method.clone(),
            estimated_tps: item.estimated_tps,
            residency_mode: item.residency_tag.clone(),
        });
    }
    if !resp.active_sources.iter().any(|s| s == "Magnitude Hardware") {
        resp.active_sources.push("Magnitude Hardware".to_string());
    }
}

/// C13-H01: Resolves the exact unambiguous installed Ollama tag corresponding to a catalog
/// `source_ref` so Studio binds uninstall confirmations to the concrete tag on disk!
pub fn resolve_catalog_installed_ollama_tag(
    installed_ollama: &[String],
    source_ref: &str,
) -> Option<String> {
    let want = source_ref.trim();
    if want.is_empty() {
        return None;
    }
    if let Some(exact) = installed_ollama.iter().find(|im| im.eq_ignore_ascii_case(want)) {
        return Some(exact.clone());
    }
    if !want.contains(':') {
        let latest = format!("{want}:latest");
        if let Some(exact_latest) = installed_ollama
            .iter()
            .find(|im| im.eq_ignore_ascii_case(&latest))
        {
            return Some(exact_latest.clone());
        }
        let pref = format!("{}:", want.to_ascii_lowercase());
        let matches: Vec<&String> = installed_ollama
            .iter()
            .filter(|im| im.to_ascii_lowercase().starts_with(&pref))
            .collect();
        if matches.len() == 1 {
            return Some(matches[0].clone());
        }
    }
    None
}
