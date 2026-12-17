# Equinox

**One local Rust hub that connects Claude Code, Codex, and Gemini — and puts your own GPU to work for $0.**

[![License: MIT](https://img.shields.io/badge/Source_License-MIT-22c55e.svg)](./LICENSE)
[![Commercial Binaries](https://img.shields.io/badge/Official_Binaries-Free_Personal_%7C_%2439_Pro-0ea5e9.svg)](https://equinox.outfight.studio/#pricing)
[![Rust](https://img.shields.io/badge/Runtime-Single_Rust_Binary-f97316.svg)](#quick-start)

Equinox is a single native Rust binary (typically ~7.5–9 MB on disk, ~25–40 MB idle RAM on Windows/Linux) that runs locally at `127.0.0.1:7420` between your frontier AI coding clients (**Claude Code**, **OpenAI Codex**, **Gemini / Antigravity**) and your **local LLM runtime** (`Ollama`, `LM Studio`, or `llama-server`).

Stop burning expensive frontier quotas on noisy terminal logs, duplicate exploration, cross-agent file collisions, and routine unit tests.

> **Website, Live GPU Benchmark Leaderboard & Official Binaries:** [https://equinox.outfight.studio](https://equinox.outfight.studio)

---

## Why Equinox Exists

Power users running multiple AI subscriptions hit four walls every single day:

1. **Zero coordination between tools:** Claude Code, Codex, and Gemini have no shared memory, overwrite each other's files, and lose context whenever you hit a weekly limit and hand off work.
2. **Frontier token burn on mechanical work:** Reading 2,000-line test logs, compressing diffs, generating unit tests, and drafting i18n/mock files drain paid weekly quotas fast.
3. **Naive local LLM offload fails silently:** Small 8B–14B models hallucinate diffs when given huge multi-file prompts — and one generalist local model rarely excels at both fast log compression and exact code edits.
4. **Cloud orchestration tools want another $40/mo subscription + your source code:** Equinox is **100% local-first, MIT-licensed source**, ships with zero telemetry enabled by default, and verifies commercial keys strictly offline.

---

## Measured Proof (From Our Own Production Workload)

### 1. Seven-Hour Autonomous Multi-Provider Sprint
Running **Codex** + **Gemini** + **Local GPU** together through Equinox on an active Godot 4 city-simulation codebase (369 vehicles, 412 pedestrians, 38 formations):
- **Simulation speed recovered:** `0.4× → 1.000×` sustained at **`119.94 FPS`**
- **Continuous coordination:** **108 overwatch ticks** over ~7 hours (`23:54 → 07:03`)
- **File collisions:** **0** (enforced via Equinox advisory file leases + peer inbox)
- **Local GPU spend:** **$0** (dual-role routing inside 16 GB VRAM)

### 2. Why Dual-Role Local Routing Beats One Local Model (RTX 4080 SUPER, 16 GB VRAM)
In our local 2-task deterministic editing smoke test (`replace_lines` / `patch_file` verified by `node --test` and GDScript syntax check) vs. fast context compression on an RTX 4080 SUPER:

| Role | Local Model | Footprint | 2-Task Smoke Edit Pass | Why Equinox Assigns This Role |
|---|---|---|---|---|
| **Fast / Compression / Shadow Copilot** | `granite4:tiny-h` | 4.2 GB | 0 / 2 | High throughput for `equinox_compress_context`, log summaries, and read-only diff pre-reviews |
| **Atomic Code Worker (`coder_model`)** | `rnj-1:latest` | 5.1 GB | **2 / 2** | Reliable line-accurate `replace_lines` + `patch_file` edits verified by automated test runners |
| **Combined Dual-Role Budget** | Both loaded | **9.3 GB** | **2 / 2 on L1 slices** | Fits inside 16 GB VRAM with ~6.7 GB headroom — avoids system RAM swap freeze |

*Honest guardrail:* Local 8B–14B models deliver positive net ROI on **atomic slices (1–2 files, <=450 lines, exact verification command)** — never treat a 2-task smoke check as universal reliability. Complex architecture and multi-file refactors stay on frontier models, and Equinox tracks net ROI (gross tokens saved minus frontier review cost) per provider × model × difficulty tier automatically.

---

## Core Capabilities

- **Cross-Provider Shared Brain & Handoffs (SQLite + FTS5):** Instant `equinox_get_context`, structured session handoffs (`equinox_handoff_session`), advisory file leases (`equinox_lease_files`), and async peer inbox (`equinox_agent_send` / `equinox_agent_inbox`) across Claude, Codex, and Gemini.
- **Harness² Local Offload (`equinox_offload_task`):** Runs atomic work orders on your local GPU with line-accurate `replace_lines` + 3-tier resilient `patch_file`, optional git worktree isolation, and automatic verification command checks.
- **Zero-GPU CLI Output Filter (`equinox filter` / `equinox_run_filtered`):** Deterministically strips repetitive `git diff`, `cargo test`, `vitest`, and `pytest` noise (typically 60–90% fewer tokens) in milliseconds without touching the GPU, while retaining error diagnostics.
- **Dual-Role Local Model Routing:** Automatically splits fast context compression (`model`) from surgical code editing (`coder_model`) with hardware VRAM/RAM spill guards.
- **Shadow Copilot & Active Economy:** When your local GPU is idle while frontier agents edit code, Equinox runs read-only diff pre-reviews and test blueprints for **$0** without touching repository files.
- **Weekly Quota & Economics Ledger (`equinox cost`):** Tracks API-equivalent value vs. your subscription tiers, staggered weekly reset days, and per-project spend.
- **CLI-First + MCP Hybrid:** Works over stdio/HTTP MCP *or* lean CLI subcommands (`equinox context`, `equinox lease`, `equinox inbox`, `equinox offload`) to minimize Turn-0 schema overhead.

---

## Quick Start

### Option A: Official Pre-Built Binaries (Recommended)
Download official pre-built release archives (published with `SHA256SUMS.txt` integrity checksums) for Windows, macOS (Apple Silicon & Intel), and Linux (x64 & ARM64) at [https://equinox.outfight.studio](https://equinox.outfight.studio) or from [GitHub Releases](../../releases):

```bash
equinox serve --open      # Launches daemon on 127.0.0.1:7420 and opens Equinox Studio
equinox doctor            # Verifies GPU/VRAM, Ollama/llama-server, and MCP client configs
```

### Option B: Compile From Source (100% Free Forever Under MIT)

Requirements: Rust stable (`edition = "2024"`) and Node.js 24 (matching CI).

```bash
git clone https://github.com/outfight-studio/equinox.git
cd equinox
npm --prefix web ci
npm --prefix web run build
cargo build --release --locked
./target/release/equinox serve --open
```

### Connect Your AI Clients (1-Click in UI or Manual MCP)
Inside Equinox Studio (`http://127.0.0.1:7420`), click **Connect** for Claude Code, Codex, and Antigravity/Gemini — or add the stdio MCP entry manually:

```json
{
  "mcpServers": {
    "equinox": {
      "command": "/path/to/equinox",
      "args": ["mcp"]
    }
  }
}
```

---

## CLI Reference

```bash
equinox serve --open           # Start hub daemon + dashboard + MCP HTTP server
equinox status                 # Hardware, VRAM, connected providers, and savings telemetry
equinox doctor                 # Full environment diagnostics
equinox context                # Print compact Shared Brain + active leases + unread inbox
equinox lease --repo . --files src/a.rs,src/b.rs
equinox inbox --to codex --subject "Wave 2" --body "Ready for review"
equinox offload --title "Add unit tests" --spec "..." --repo . --verify "cargo test" --wait
equinox filter -- cargo test   # Deterministic low-latency noise filter (zero GPU)
equinox cost --days 30         # AI economics & ROI ledger
equinox license status         # Offline Ed25519 commercial binary license standing
```

---

## Licensing (MIT Source + Yaak-Style Commercial Binaries)

Equinox is built to stay sustainable without rug-pulling developers:

| Edition | Cost | License & Terms |
|---|---|---|
| **Source Code (Build Yourself)** | **$0 forever** | 100% [MIT License](./LICENSE) — personal or commercial use, zero paywalled features |
| **Personal / Non-Commercial Binary** | **$0** | Free official pre-built binaries for non-commercial personal, hobby, student, academic, and OSS work |
| **Individual Pro Binary** | **US$ 39 / year** | Official pre-built binaries for commercial work (1 developer), 12 months of updates + **perpetual fallback** on releases <= `updates_until`, offline Ed25519 key |
| **Company Binary** | **US$ 99 / seat / year** | Team commercial binary license, corporate invoices/tax receipts, 12 months of updates + **perpetual fallback** per seat on releases <= `updates_until`, offline Ed25519 keys |

See [LICENSE](./LICENSE), [LICENSE-COMMERCIAL.md](./LICENSE-COMMERCIAL.md), and [TRADEMARK.md](./TRADEMARK.md).

---

## Benchmark Your GPU & Join the Public Leaderboard

Run our reproducible local editing + compression suite on your own GPU (opt-in submission sends hardware model, local LLM tag, score, and throughput metrics only — never source code, file paths, or account identifiers):

```bash
node scripts/gtm/benchmark-card.mjs --submit https://equinox.outfight.studio/api/benchmarks
```
