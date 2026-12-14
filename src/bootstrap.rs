use crate::config::{EquinoxConfig, HardwareProfile};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpSetupSnippets {
    pub http_endpoint: String,
    pub claude_cli_http: String,
    pub claude_cli_stdio: String,
    pub codex_toml: String,
    pub gemini_json: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Qwen4BootstrapPlan {
    pub repo_id: String,
    pub base_ple_repo: String,
    pub recommended_quant: String,
    pub hardware_summary: String,
    pub ple_warning: String,
    pub download_commands: Vec<String>,
    pub llama_server_command: String,
    pub equinox_config_snippet: String,
}

pub fn build_mcp_snippets(cfg: &EquinoxConfig) -> McpSetupSnippets {
    let http_endpoint = format!("{}/mcp", cfg.base_url());
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| "equinox".to_string());

    let claude_cli_http = format!(
        "claude mcp add --transport http equinox {http_endpoint}"
    );
    let claude_cli_stdio = format!(
        "claude mcp add equinox -- \"{exe}\" mcp"
    );
    let codex_toml = format!(
        r#"# Add to ~/.codex/config.toml
[mcp_servers.equinox]
command = "{exe}"
args = ["mcp"]
"#
    );
    let gemini_json = format!(
        r#"{{
  "mcpServers": {{
    "equinox": {{
      "command": "{exe}",
      "args": ["mcp"]
    }}
  }}
}}"#
    );

    McpSetupSnippets {
        http_endpoint,
        claude_cli_http,
        claude_cli_stdio,
        codex_toml,
        gemini_json,
    }
}

pub fn build_qwen4_bootstrap(cfg: &EquinoxConfig, hw: &HardwareProfile) -> Qwen4BootstrapPlan {
    let vram = hw.gpu.as_ref().map(|g| g.vram_total_mb).unwrap_or(0);
    let (quant_file, ngl) = if vram >= 24_000 {
        ("Qwen4-35B-A3B-Fable-5-Coding-Distilled-Q5_K_M.gguf", 99)
    } else if vram >= 15_000 {
        ("Qwen4-35B-A3B-Fable-5-Coding-Distilled-IQ4_XS.gguf", 99)
    } else if vram >= 8_000 {
        ("Qwen4-35B-A3B-Fable-5-Coding-Distilled-IQ2_XXS.gguf", 45)
    } else {
        ("Qwen4-35B-A3B-Fable-5-Coding-Distilled-IQ2_XXS.gguf", 0)
    };

    let models_dir = EquinoxConfig::home_dir()
        .join("models")
        .join("qwen4-fable5")
        .to_string_lossy()
        .replace('\\', "/");

    let model_full = format!("{models_dir}/{quant_file}");
    let engram_file = if hw.ram_total_mb >= 48_000 {
        "engram/Qwen4-35B-A3B-engram-Q8_0.gguf_file"
    } else {
        "engram/Qwen4-35B-A3B-engram-IQ4_NL.gguf_file"
    };
    let ple_full = format!(
        "{models_dir}/{}",
        engram_file.trim_end_matches("_file")
    );
    let port = cfg
        .local_engine
        .endpoint
        .rsplit(':')
        .next()
        .and_then(|s| s.split('/').next())
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(8080);

    let download_commands = vec![
        format!("mkdir -p \"{models_dir}\""),
        format!(
            "uvx --from huggingface_hub hf download banyohavlusu23/Qwen4-35B-A3B-Fable-5-Coding-Distilled-GGUF --include \"*IQ4_XS*\" --local-dir \"{models_dir}\""
        ),
        format!(
            "uvx --from huggingface_hub hf download unsloth/Qwen4-35B-A3B-GGUF {engram_file} --local-dir \"{models_dir}\""
        ),
    ];

    let llama_server_command = format!(
        "llama-server -m \"{model_full}\" --ple \"{ple_full}\" --lazy-mode on -ot per_layer_token_embd=CPU -c 32768 -ngl {ngl} -ctk q8_0 -ctv q8_0 --spec-type draft-mtp --jinja --host 127.0.0.1 --port {port}"
    );

    let equinox_config_snippet = format!(
        r#"[local_engine]
mode = "managed_llama_server"
endpoint = "http://127.0.0.1:{port}/v1"
model = "Qwen4-35B-A3B-Fable-5-Coding-Distilled"
idle_unload_secs = 600
llama_server_bin = "llama-server"
model_path = "{model_full}"
ple_path = "{ple_full}"
ctx_size = 32768
gpu_layers = {ngl}
kv_cache_type = "q8_0"
spec_mtp = true
lazy_mode = "auto"
"#
    );

    let gpu_label = hw
        .gpu
        .as_ref()
        .map(|g| format!("{} ({:.1} GB VRAM)", g.name, g.vram_total_mb as f64 / 1024.0))
        .unwrap_or_else(|| "No discrete NVIDIA GPU".to_string());

    Qwen4BootstrapPlan {
        repo_id: "banyohavlusu23/Qwen4-35B-A3B-Fable-5-Coding-Distilled-GGUF".to_string(),
        base_ple_repo: "unsloth/Qwen4-35B-A3B-GGUF (PLE/Engram table)".to_string(),
        recommended_quant: hw.recommended_quant.clone(),
        hardware_summary: format!(
            "{} | {:.1} GB RAM | {}",
            gpu_label,
            hw.ram_total_mb as f64 / 1024.0,
            hw.cpu_brand
        ),
        ple_warning: "Qwen4-35B-A3B uses an unchanged ~20.5B Per-Layer Embedding (PLE/Engram) table that is NOT bundled inside the Fable-5 fine-tune GGUF. You MUST pass --ple <engram.gguf> --lazy-mode auto so llama-server streams/maps it in RAM/SSD without exhausting VRAM.".to_string(),
        download_commands,
        llama_server_command,
        equinox_config_snippet,
    }
}
