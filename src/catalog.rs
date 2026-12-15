use crate::config::HardwareProfile;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkScore {
    /// Human-friendly category in Portuguese (e.g. "Agentes de Código", "Código", "Raciocínio")
    pub label: String,
    /// Official benchmark name (e.g. "SWE-bench Verified", "LiveCodeBench v6", "BFCL v4")
    pub benchmark: String,
    /// Numeric percentage 0..100 for bar width
    pub score: f32,
    /// Display string (e.g. "61.8%", "76.0%+")
    pub display: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelSpec {
    pub id: String,
    pub name: String,
    pub tagline: String,
    pub reason: String,
    /// "ollama" | "llama_server_qwen4"
    pub install_method: String,
    /// Ollama tag (e.g. "qwen4") or HuggingFace repo ID
    pub source_ref: String,
    pub size_gb: f32,
    pub min_vram_gb: f32,
    pub ideal_vram_gb: f32,
    pub min_ram_gb: f32,
    pub best_for: Vec<String>, // "coding" | "balanced" | "fast"
    pub speed_hint: String,
    pub highlights: Vec<String>,
    pub benchmarks: Vec<BenchmarkScore>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelRecommendation {
    pub id: String,
    pub name: String,
    pub tagline: String,
    pub reason: String,
    pub install_method: String,
    pub source_ref: String,
    pub size_gb: f32,
    pub speed_hint: String,
    pub highlights: Vec<String>,
    pub benchmarks: Vec<BenchmarkScore>,
    /// "ideal" | "good" | "tight" | "too_heavy"
    pub fit: String,
    pub fit_label: String,
    pub recommended: bool,
    pub already_installed: bool,
    pub active: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogResponse {
    pub use_case: String,
    pub hardware_tier_label: String,
    pub effective_vram_gb: f32,
    pub ram_gb: f32,
    pub models: Vec<ModelRecommendation>,
}

fn bm(label: &str, benchmark: &str, score: f32, display: &str) -> BenchmarkScore {
    BenchmarkScore {
        label: label.into(),
        benchmark: benchmark.into(),
        score,
        display: display.into(),
    }
}

pub fn all_models() -> Vec<ModelSpec> {
    vec![
        ModelSpec {
            id: "qwen4".into(),
            name: "Qwen 4 (35B-A3B)".into(),
            tagline: "Mais novo e eficiente para código + agentes".into(),
            reason: "Lançamento mais recente (MoE 35B com só 3B ativos): velocidade absurda com qualidade de modelo grande, 1 clique via Ollama.".into(),
            install_method: "ollama".into(),
            source_ref: "qwen4".into(),
            size_gb: 20.0,
            min_vram_gb: 14.0,
            ideal_vram_gb: 15.5,
            min_ram_gb: 24.0,
            best_for: vec!["coding".into(), "balanced".into()],
            speed_hint: "~35–55 tok/s".into(),
            highlights: vec!["Código & Agentes".into(), "Tool Calling".into(), "1 clique (Ollama)".into()],
            benchmarks: vec![
                bm("Agentes", "DeepSWE", 61.8, "61.8%"),
                bm("Código", "LiveCodeBench v6", 76.0, "76.0%"),
                bm("Ferramentas", "BFCL v4", 80.0, "80.0%"),
                bm("Raciocínio", "GPQA Diamond", 86.9, "86.9%"),
            ],
        },
        ModelSpec {
            id: "qwen4-fable5".into(),
            name: "Qwen4 35B Coding (Fable-5)".into(),
            tagline: "Versão destilada especialista em programação".into(),
            reason: "Ajustado em trajetórias avançadas de código e debug sobre o Qwen4-35B. O Equinox baixa automaticamente o motor CUDA + modelo IQ4_XS + tabela PLE.".into(),
            install_method: "llama_server_qwen4".into(),
            source_ref: "banyohavlusu23/Qwen4-35B-A3B-Fable-5-Coding-Distilled-GGUF".into(),
            size_gb: 26.0,
            min_vram_gb: 14.5,
            ideal_vram_gb: 15.5,
            min_ram_gb: 28.0,
            best_for: vec!["coding".into()],
            speed_hint: "~30–50 tok/s".into(),
            highlights: vec!["Destilado p/ Código".into(), "Híbrido GPU + RAM".into(), "Precisa ~15 GB RAM livre".into()],
            benchmarks: vec![
                bm("Agentes", "Base DeepSWE + LoRA Fable-5", 64.0, "61.8%+"),
                bm("Código", "Base LiveCode v6 + LoRA", 78.0, "76.0%+"),
                bm("Ferramentas", "Base BFCL v4", 80.0, "80.0%"),
                bm("Raciocínio", "Base GPQA Diamond", 86.9, "86.9%"),
            ],
        },
        ModelSpec {
            id: "qwen2.5-coder:14b".into(),
            name: "Qwen 2.5 Coder 14B (Especialista)".into(),
            tagline: "Especialista em código · 100% VRAM em 16 GB".into(),
            reason: "Treinado 100% em código (9 GB): cabe inteiro em 16 GB VRAM com 7 GB de folga para contexto longo, sem spill na CPU e sem falsas recusas.".into(),
            install_method: "ollama".into(),
            source_ref: "qwen2.5-coder:14b".into(),
            size_gb: 9.0,
            min_vram_gb: 10.0,
            ideal_vram_gb: 15.0,
            min_ram_gb: 16.0,
            best_for: vec!["coding".into(), "balanced".into()],
            speed_hint: "~55–80 tok/s".into(),
            highlights: vec!["Especialista Código".into(), "100% VRAM · 0 GB RAM".into(), "Zero Recusas".into()],
            benchmarks: vec![
                bm("Código", "LiveCodeBench / HumanEval+", 88.4, "88.4%"),
                bm("Folga VRAM", "9 GB em placa 16 GB", 92.0, "Excelente"),
                bm("Estabilidade", "Sem spill CPU / sem recusa", 95.0, "95%"),
            ],
        },
        ModelSpec {
            id: "gpt-oss:20b".into(),
            name: "GPT-OSS 20B (OpenAI)".into(),
            tagline: "Raciocínio geral 21B MoE (justo em 16 GB)".into(),
            reason: "MoE de 21B (3.6B ativos) da OpenAI. Rápido quando cabe 100% na VRAM, mas fica justo em 16 GB e pode ter falsas recusas em código complexo — prefira Qwen 2.5 Coder 14B ou Devstral para coding.".into(),
            install_method: "ollama".into(),
            source_ref: "gpt-oss:20b".into(),
            size_gb: 13.7,
            min_vram_gb: 14.5,
            ideal_vram_gb: 20.0,
            min_ram_gb: 16.0,
            best_for: vec!["balanced".into()],
            speed_hint: "~45–90 tok/s".into(),
            highlights: vec!["Justo em 16 GB".into(), "Raciocínio Geral".into(), "OpenAI Open".into()],
            benchmarks: vec![
                bm("Agentes", "SWE-bench Verified", 60.7, "60.7%"),
                bm("Código", "LiveCodeBench (high)", 70.0, "70.0%"),
                bm("Folga VRAM", "13.7 GB em placa 16 GB", 52.0, "Justa"),
            ],
        },
        ModelSpec {
            id: "qwen3-coder".into(),
            name: "Qwen3-Coder (30B-A3B)".into(),
            tagline: "Especialista em repositórios e refatoração".into(),
            reason: "Arquitetura MoE focada 100% em engenharia de software e contexto longo de múltiplos arquivos.".into(),
            install_method: "ollama".into(),
            source_ref: "qwen3-coder".into(),
            size_gb: 18.0,
            min_vram_gb: 15.0,
            ideal_vram_gb: 20.0,
            min_ram_gb: 24.0,
            best_for: vec!["coding".into()],
            speed_hint: "~35–55 tok/s".into(),
            highlights: vec!["Multi-arquivo".into(), "Contexto 256K".into()],
            benchmarks: vec![
                bm("Agentes", "SWE-bench Verified", 51.6, "51.6%"),
                bm("Código", "LiveCodeBench v6", 66.0, "66.0%"),
                bm("Ferramentas", "BFCL v3", 62.2, "62.2%"),
            ],
        },
        ModelSpec {
            id: "devstral-small-2".into(),
            name: "Devstral Small 2 (24B)".into(),
            tagline: "Especialista SWE-bench para agentes de código".into(),
            reason: "Criado pela Mistral + All Hands AI especificamente para edição agêntica de repositórios e tool-calling (68% SWE-bench Verified).".into(),
            install_method: "ollama".into(),
            source_ref: "devstral-small-2".into(),
            size_gb: 14.3,
            min_vram_gb: 14.5,
            ideal_vram_gb: 16.0,
            min_ram_gb: 24.0,
            best_for: vec!["coding".into()],
            speed_hint: "~30–50 tok/s".into(),
            highlights: vec!["Mistral SWE 68%".into(), "Agente de Código".into(), "1 clique (Ollama)".into()],
            benchmarks: vec![
                bm("Agentes", "SWE-bench Verified", 68.0, "68.0%"),
                bm("Código", "LiveCodeBench", 41.0, "41.0%"),
            ],
        },
        ModelSpec {
            id: "gemma4:26b".into(),
            name: "Gemma 4 26B (Google MoE)".into(),
            tagline: "Melhor equilíbrio para uso geral, texto e visão".into(),
            reason: "Nova geração da Google (MoE 26B-A4B): excelente em português, multimodal (lê imagens) e ótimo em rotinas diárias — menos indicado para agentes SWE.".into(),
            install_method: "ollama".into(),
            source_ref: "gemma4:26b".into(),
            size_gb: 16.0,
            min_vram_gb: 14.0,
            ideal_vram_gb: 15.5,
            min_ram_gb: 24.0,
            best_for: vec!["balanced".into()],
            speed_hint: "~40–60 tok/s".into(),
            highlights: vec!["Google Gemma 4".into(), "Visão + Texto".into(), "Português ótimo".into()],
            benchmarks: vec![
                bm("Geral", "MMLU-Pro", 82.6, "82.6%"),
                bm("Código", "LiveCodeBench v6", 77.1, "77.1%"),
                bm("Agentes", "SWE-bench Verified", 17.4, "17.4%"),
            ],
        },
        ModelSpec {
            id: "gemma4:12b".into(),
            name: "Gemma 4 12B (Google)".into(),
            tagline: "Rápido, versátil e ótimo em GPUs de 8–12 GB".into(),
            reason: "Equilíbrio ideal entre qualidade, velocidade e pouco uso de placa de vídeo — funciona super bem para rotinas e código leve.".into(),
            install_method: "ollama".into(),
            source_ref: "gemma4:12b".into(),
            size_gb: 8.0,
            min_vram_gb: 7.5,
            ideal_vram_gb: 10.0,
            min_ram_gb: 16.0,
            best_for: vec!["balanced".into(), "fast".into(), "coding".into()],
            speed_hint: "~55–85 tok/s".into(),
            highlights: vec!["8–12 GB VRAM".into(), "Multimodal".into(), "Ágil".into()],
            benchmarks: vec![
                bm("Geral", "MMLU-Pro", 77.2, "77.2%"),
                bm("Código", "LiveCodeBench v6", 72.0, "72.0%"),
                bm("Conhecimento", "MMLU padrão", 85.9, "85.9%"),
            ],
        },
        ModelSpec {
            id: "qwen3.5:9b".into(),
            name: "Qwen 3.5 9B".into(),
            tagline: "Código rápido deixando a GPU livre".into(),
            reason: "Ocupa só ~6 GB e surpreende em agentes de código (51.2% SWE) — ideal para GPUs de 8 GB ou para rodar em segundo plano.".into(),
            install_method: "ollama".into(),
            source_ref: "qwen3.5:9b".into(),
            size_gb: 6.0,
            min_vram_gb: 6.0,
            ideal_vram_gb: 7.5,
            min_ram_gb: 12.0,
            best_for: vec!["fast".into(), "coding".into()],
            speed_hint: "~70–110 tok/s".into(),
            highlights: vec!["100% VRAM · 0 GB RAM".into(), "Ideal c/ 3 IAs em paralelo".into()],
            benchmarks: vec![
                bm("Agentes", "SWE-bench Verified", 51.2, "51.2%"),
                bm("Código", "LiveCodeBench v6", 69.8, "69.8%"),
            ],
        },
        ModelSpec {
            id: "gemma4:e4b".into(),
            name: "Gemma 4 E4B (Ultra-Leve)".into(),
            tagline: "Roda bem em qualquer notebook comum".into(),
            reason: "Apenas ~3.5 GB — funciona até sem placa de vídeo dedicada para resumos, rotinas diárias e perguntas rápidas.".into(),
            install_method: "ollama".into(),
            source_ref: "gemma4:e4b".into(),
            size_gb: 3.5,
            min_vram_gb: 0.0,
            ideal_vram_gb: 4.0,
            min_ram_gb: 8.0,
            best_for: vec!["fast".into(), "balanced".into()],
            speed_hint: "~80–130 tok/s".into(),
            highlights: vec!["Qualquer PC".into(), "3.5 GB".into()],
            benchmarks: vec![
                bm("Geral", "MMLU-Pro", 69.4, "69.4%"),
                bm("Código", "LiveCodeBench v6", 52.0, "52.0%"),
                bm("Conhecimento", "MMLU padrão", 81.0, "81.0%"),
            ],
        },
    ]
}

pub fn recommend_for_hardware(
    hw: &HardwareProfile,
    use_case: &str,
    installed_ollama: &[String],
    active_model: &str,
    qwen4_fable_present: bool,
) -> CatalogResponse {
    let normalized_use = match use_case {
        "balanced" | "fast" => use_case,
        _ => "coding",
    };

    let ram_gb = (hw.ram_total_mb as f32) / 1024.0;
    let is_apple_silicon = hw.os == "macos" && hw.arch == "aarch64";
    let effective_vram_gb = if let Some(ref g) = hw.gpu {
        (g.vram_total_mb as f32) / 1024.0
    } else if is_apple_silicon {
        ram_gb * 0.70
    } else {
        0.0
    };

    let tier_label = if effective_vram_gb >= 22.0 {
        "Estação Avançada (24 GB+ VRAM)".to_string()
    } else if effective_vram_gb >= 14.5 {
        format!(
            "Alto Desempenho ({:.0} GB VRAM · {:.0} GB RAM)",
            effective_vram_gb, ram_gb
        )
    } else if effective_vram_gb >= 7.5 {
        format!(
            "Intermediário ({:.0} GB VRAM · {:.0} GB RAM)",
            effective_vram_gb, ram_gb
        )
    } else {
        format!("Compacto / Notebook ({:.0} GB RAM)", ram_gb)
    };

    let mut scored: Vec<(i32, ModelRecommendation)> = all_models()
        .into_iter()
        .map(|m| {
            let (fit, fit_label, fit_score) = if effective_vram_gb >= m.ideal_vram_gb
                && ram_gb >= m.min_ram_gb
            {
                ("ideal", "Perfeito pro seu PC", 40)
            } else if effective_vram_gb >= m.min_vram_gb && ram_gb >= m.min_ram_gb {
                ("good", "Roda bem no seu PC", 30)
            } else if effective_vram_gb == 0.0 && m.min_vram_gb == 0.0 && ram_gb >= m.min_ram_gb {
                ("ideal", "Ideal p/ notebook", 38)
            } else if ram_gb >= m.size_gb + 6.0 && effective_vram_gb >= m.min_vram_gb * 0.7 {
                ("tight", "No limite (usa RAM)", 10)
            } else {
                ("too_heavy", "Pesado pro seu PC", -50)
            };

            let use_score = if let Some(pos) = m.best_for.iter().position(|u| u == normalized_use) {
                if pos == 0 { 50 } else { 32 }
            } else {
                5
            };

            let capability_bonus = match normalized_use {
                "fast" => ((22.0 - m.size_gb).max(0.0) * 1.5) as i32,
                _ => {
                    if fit == "ideal" || fit == "good" {
                        (m.size_gb.min(26.0) * 0.9) as i32
                    } else {
                        0
                    }
                }
            };

            let friction_bonus = if m.install_method == "ollama" { 12 } else { 2 };

            let installed = if m.install_method == "ollama" {
                installed_ollama.iter().any(|im| {
                    im == &m.source_ref
                        || im.starts_with(&format!("{}:", m.source_ref))
                })
            } else {
                qwen4_fable_present
            };

            let active = active_model == m.source_ref
                || active_model.starts_with(&format!("{}:", m.source_ref))
                || (m.id == "qwen4-fable5"
                    && active_model.to_ascii_lowercase().contains("fable-5"));

            let total_score = fit_score + use_score + capability_bonus + friction_bonus;
            (
                total_score,
                ModelRecommendation {
                    id: m.id,
                    name: m.name,
                    tagline: m.tagline,
                    reason: m.reason,
                    install_method: m.install_method,
                    source_ref: m.source_ref,
                    size_gb: m.size_gb,
                    speed_hint: m.speed_hint,
                    highlights: m.highlights,
                    benchmarks: m.benchmarks,
                    fit: fit.to_string(),
                    fit_label: fit_label.to_string(),
                    recommended: false,
                    already_installed: installed,
                    active,
                },
            )
        })
        .collect();

    scored.sort_by(|a, b| b.0.cmp(&a.0));

    let mut models: Vec<ModelRecommendation> = scored.into_iter().map(|(_, m)| m).collect();
    if let Some(best) = models.iter_mut().find(|m| m.fit != "too_heavy") {
        best.recommended = true;
    }

    CatalogResponse {
        use_case: normalized_use.to_string(),
        hardware_tier_label: tier_label,
        effective_vram_gb: (effective_vram_gb * 10.0).round() / 10.0,
        ram_gb: (ram_gb * 10.0).round() / 10.0,
        models,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::GpuInfo;

    #[test]
    fn picks_qwen4_for_16gb_vram_coding_and_gemma_e4b_for_cpu_laptop() {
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
        assert_eq!(top.id, "qwen4");
        assert!(!top.benchmarks.is_empty());

        let laptop = HardwareProfile {
            gpu: None,
            ram_total_mb: 16384,
            ..desktop
        };
        let rec_lap = recommend_for_hardware(&laptop, "coding", &[], "", false);
        let top_lap = rec_lap.models.iter().find(|m| m.recommended).unwrap();
        assert_eq!(top_lap.id, "gemma4:e4b");
    }
}
