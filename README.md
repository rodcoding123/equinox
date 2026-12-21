# Equinox

**One local Rust hub that connects Claude Code, Codex, and Gemini — and puts your own GPU to work for $0.**

[![License: MIT](https://img.shields.io/badge/Source_License-MIT-22c55e.svg)](./LICENSE)
[![Commercial Binaries](https://img.shields.io/badge/Official_Binaries-Free_Personal_%7C_%2439_Pro-0ea5e9.svg)](https://equinox.outfight.studio/#pricing)
[![Rust](https://img.shields.io/badge/Runtime-Single_Rust_Binary-f97316.svg)](#quick-start)
[![Empirical Benchmark](https://img.shields.io/badge/Open_Benchmark-eqx--bench%2Fv1-8b5cf6.svg)](https://equinox.outfight.studio/#glass-box)

![Equinox — Three AIs. One memory.](./site/public/og-card.png)

Equinox is a single native Rust binary (~7–18 MB on disk, ~30–40 MB idle RAM, embedded React Studio UI) running strictly on `127.0.0.1:7420` between your frontier AI coding clients (**Claude Code**, **OpenAI Codex**, **Gemini / Antigravity**) and your **local LLM runtime** (**Ollama**, **Magnitude** MoE/NVMe, **LM Studio**, or **llama-server**).

Stop burning paid weekly frontier quotas on noisy terminal logs, duplicate exploration, cross-agent file collisions, and routine unit tests.

> **Website, Live Empirical AI Benchmark & Official Binaries:** [https://equinox.outfight.studio](https://equinox.outfight.studio)

---

## 1-Prompt Safe Setup (Minimal Footprint First)

Tell **Claude Code**, **OpenAI Codex**, or **Antigravity / Gemini**:

```text
Install https://equinox.outfight.studio (--mcp-only)
```

The root URL serves a neutral, Glass-Box setup reference to AI agents & CLIs (`Accept: text/markdown` / `text/plain` / `curl`, or [`/prompt`](https://equinox.outfight.studio/prompt)) while serving the full web page to browsers:
- **Zero intrusion on Day 1 (`--mcp-only`):** registers ONLY the local `equinox` MCP server — **zero `PreToolUse` hooks** and **zero edits to `CLAUDE.md`/`AGENTS.md`/`GEMINI.md`**. Never touches external connectors (Drive, Canva, Gmail, etc.). Optional hooks can be enabled later inside Equinox Studio.
- **Cryptographic Build Provenance (Sigstore) + SHA-256:** official binaries carry GitHub Actions Sigstore attestations verifiable with `gh attestation verify <archive> -R rodcoding123/equinox` — or compile directly from this MIT repo.
- **Read-only dry run first + 1-command rollback:** `equinox onboard --mcp-only` writes zero files; `equinox onboard --apply --mcp-only` creates write-once `*.equinox.orig.bak` backups; `equinox uninstall --restore` cleanly undoes everything.

---

## Why Equinox Exists

Power users running multiple AI subscriptions hit four walls every single day:

1. **Zero coordination between tools:** Claude Code, Codex, and Gemini have no shared memory, overwrite each other's files, and lose context whenever you hit a weekly quota cap and hand off work.
2. **Frontier token burn on mechanical work:** Reading 2,000-line test logs, compressing diffs, generating unit tests, and drafting i18n/mock files drain paid weekly quotas fast.
3. **Naive local LLM offload fails silently:** Small local models hallucinate diffs when given large multi-file prompts — and one generalist model rarely excels at both fast log compression and exact code edits.
4. **Cloud orchestrators want another $40/mo subscription + your source code:** Equinox is **100% local-first, MIT-licensed source**, ships with **telemetry off by default**, and verifies commercial keys strictly offline via Ed25519.

---

## Core Capabilities

- **Cross-Provider Shared Brain & Handoffs (SQLite + FTS5):** Instant `equinox_get_context`, structured session handoffs (`equinox_handoff_session`), advisory file leases (`equinox_lease_files`), and async peer inbox (`equinox_agent_send` / `equinox_agent_inbox`) across Claude, Codex, and Gemini.
- **Harness² Local Offload (`equinox_offload_task`):** Runs atomic work orders on your local GPU with line-accurate `replace_lines` + 3-tier resilient `patch_file`, isolated git worktrees, and mandatory verification commands before anything touches your branch.
- **Dual-Lane Local GPU Routing (Ollama + Magnitude):** Pairs a fast local compressor with an atomic coder (including MoE/NVMe models via Magnitude), guarded by live VRAM/RAM spill monitors and mutual-exclusion locks to prevent WDDM/OOM thrashing.
- **Zero-GPU CLI Output Filter (`equinox filter` / `equinox_run_filtered`):** Deterministically strips repetitive `git diff`, `cargo test`, `vitest`, and `pytest` noise (typically 60–90% fewer tokens) in milliseconds without touching the GPU, while writing full raw logs on failure.
- **Shadow Copilot & Active Economy:** When your local GPU is idle while frontier agents edit code, Equinox runs read-only diff pre-reviews and test blueprints for **$0** without touching repository files.
- **Automations & Weekly Quota Ledger (`equinox cost`):** Durable cron routines, cross-provider quota calibration with staggered weekly reset days, per-project spend, and real net-ROI tracking.
- **CLI-First + MCP Hybrid:** Works over stdio/Streamable HTTP MCP *or* lean CLI subcommands (`equinox context`, `lease`, `inbox`, `offload`, `filter`) with zero Turn-0 schema overhead.

---

## Glass-Box Telemetry & Open Empirical AI Benchmark (`eqx-bench/v1`)

Public AI benchmarks suffer from data contamination and toy prompts. Equinox is building an **open, empirical, applied AI coding benchmark** (`eqx-bench/v1`) stratified by GPU, VRAM tier, model/quantization, language family, complexity (`L0–L4`), real test verification (`unit_test_suite` vs `syntax_only`), rework rate, and net ROI:

- **Off by default:** Zero telemetry leaves your machine unless you explicitly opt in (in the 1-screen first-run Welcome Modal or `Settings → Privacy & Beta`).
- **Inspect before sending:** Live JSON preview inside the Welcome Modal and Settings shows the exact sanitized bytes and runs a local `PII Audit: PASS` check before anything is transmitted.
- **Dual fail-closed PII firewall:** Enforced locally in Rust ([`src/telemetry_upload.rs`](./src/telemetry_upload.rs)) *and* again on the ingestion server ([`site/server.mjs`](./site/server.mjs)) — zero source code, diffs, prompts, stdout, project/repo names, local file paths, emails, or tokens can ever pass.
- **Open statistical integrity:** Wilson 95% confidence intervals, `N ≥ 30` across `≥ 5` installs for official quorum, 50 obs/day/install cap, and open CSV/JSON downloads at [`/api/benchmarks/v1/export`](https://equinox.outfight.studio/api/benchmarks/v1/export?format=csv).

Read the full pledge at [equinox.outfight.studio/#glass-box](https://equinox.outfight.studio/#glass-box).

---

## Measured Proof (From Our Own Production Workload)

### 1. Seven-Hour Autonomous Multi-Provider Sprint
Running **Codex** + **Gemini** + **Local GPU** together through Equinox on an active Godot 4 city-simulation codebase (369 vehicles, 412 pedestrians, 38 formations):
- **Simulation speed recovered:** `0.4× → 1.000×` sustained at **`119.94 FPS`**
- **Continuous coordination:** **108 overwatch ticks** over ~7 hours (`23:54 → 07:03`)
- **File collisions:** **0** (enforced via Equinox advisory file leases + peer inbox)
- **Local GPU spend:** **$0** (dual-role routing inside 16 GB VRAM)

### 2. Honest Local GPU Guardrails (RTX 4080 SUPER, 16 GB VRAM)
In our measured ledger (export 2026-12-17):
- **`84.7%` first-pass rate** on narrow atomic L1 slices (59 runs, `qwen3.5:9b`)
- **`0 of 6`** on multi-file architecture-tier tasks — those stay on frontier models

*Honest guardrail:* Local models deliver positive net ROI on **atomic slices (1–2 files, ≤450 lines, exact verification command)**. Complex architecture and multi-file refactors stay on frontier models, and Equinox tracks real net ROI (gross tokens saved minus frontier review/rework cost) per provider × model × difficulty tier automatically.

---

## Quick Start

### Option A: Official Pre-Built Binaries (Recommended)
Download verified release archives (`SHA256SUMS.txt` included) for Windows x64, macOS (Apple Silicon & Intel), and Linux (x64 & ARM64) from [GitHub Releases](https://github.com/rodcoding123/equinox/releases/latest):

```bash
equinox onboard           # 100% read-only dry-run preview of detected AI clients
equinox onboard --apply   # Safe surgical wiring with immutable *.equinox.orig.bak backups
equinox serve --open      # Launches daemon on 127.0.0.1:7420 and opens Equinox Studio
equinox doctor            # Verifies GPU/VRAM, Ollama/Magnitude, and MCP client configs
```

### Option B: Compile From MIT Source (100% Free Forever)

Requirements: Rust stable (`edition = "2024"`) and Node.js 24 (matching CI).

```bash
git clone https://github.com/rodcoding123/equinox.git
cd equinox
npm --prefix web ci && npm --prefix web run build
cargo build --release --locked
./target/release/equinox onboard
```

---

## CLI Reference

```bash
equinox onboard                # Read-only dry-run preview of client wiring
equinox onboard --apply        # Apply MCP, hooks, protocol rules & local GPU wiring
equinox uninstall --restore    # Clean 1-command rollback preserving post-install edits
equinox serve --open           # Start hub daemon + Studio UI + Streamable HTTP MCP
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

Equinox is built to stay sustainable without open-core paywalls or rug-pulls:

| Edition | Cost | License & Terms |
|---|---|---|
| **Source Code (Build Yourself)** | **$0 forever** | 100% [MIT License](./LICENSE) — personal or commercial use, zero paywalled features |
| **Personal / Non-Commercial Binary** | **$0** | Free official pre-built binaries for non-commercial personal, hobby, student, academic, and OSS work |
| **Individual Pro Binary** | **US$ 39 / year** | Official pre-built binaries for commercial work (1 developer), 12 months of updates + **perpetual fallback** on releases ≤ `updates_until`, offline Ed25519 key |
| **Company Binary** | **US$ 99 / seat / year** | Team commercial binary license, corporate invoices/tax receipts, 12 months of updates + **perpetual fallback** per seat on releases ≤ `updates_until`, offline Ed25519 keys |

See [LICENSE](./LICENSE), [LICENSE-COMMERCIAL.md](./LICENSE-COMMERCIAL.md), and [TRADEMARK.md](./TRADEMARK.md).

---

## Benchmark Your GPU & Join the Open Index

Enable Glass-Box opt-in inside **Equinox Studio** (Welcome Modal or `Settings → Privacy & Beta`) to contribute verified empirical observations automatically, or run our standalone local GPU smoke benchmark card:

```bash
node scripts/gtm/benchmark-card.mjs --model qwen3.5:9b --dry-run
node scripts/gtm/benchmark-card.mjs --model qwen3.5:9b --submit https://equinox.outfight.studio/api/benchmarks
```
