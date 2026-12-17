# Equinox Bootstrap Research & Benchmark Toolkit (`scripts/gtm/`)

Three zero-dependency Node.js 24+ CLI utilities for reproducible telemetry, local GPU benchmarking, and public pain-point research:

1. **`proof-engine.mjs`** — Exports anonymized aggregate metrics from `~/.equinox/equinox.db` using the single authoritative `events` ledger (zero cross-table double counting, allowlisted provider names, groups `<2` runs suppressed):
   ```bash
   node scripts/gtm/proof-engine.mjs
   ```

2. **`benchmark-card.mjs`** — Runs a reproducible 2-task **pure-data** local Ollama benchmark (zero untrusted code execution — validates surgical `replace_lines` JSON + exact MCP JSON schema structurally), generates a `1200×630` SVG + PNG card, and supports strictly opt-in submission to `https://equinox.outfight.studio/api/benchmarks`:
   ```bash
   node scripts/gtm/benchmark-card.mjs --model rnj-1:latest
   # Inspect exact opt-in payload before sending:
   node scripts/gtm/benchmark-card.mjs --model rnj-1:latest --submit https://equinox.outfight.studio/api/benchmarks --dry-run
   ```

3. **`pain-radar.mjs`** — Read-only public discussion research digest querying Hacker News Algolia and GitHub `is:public` search, triaged locally on your GPU (`granite4:tiny-h`, $0) into internal product-research notes. Never auto-posts and never drafts copy-paste comments for public communities.
   ```bash
   node scripts/gtm/pain-radar.mjs --max 8
   ```
