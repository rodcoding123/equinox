# Equinox Commercial Binary License & Distribution Policy

Equinox follows an honest **MIT Source + Paid Official Binary** model (inspired by Yaak and Ghostty):

## 1. Source Code Is 100% MIT Licensed

Every line of code in this repository is licensed under the [MIT License](./LICENSE).
You are free to read, inspect, fork, modify, and **compile Equinox from source for free**, forever — including for commercial and enterprise work. No features are paywalled behind proprietary source branches.

## 2. Official Pre-Built Binaries (Windows, macOS, Linux)

Official pre-built release archives (published with `SHA256SUMS.txt` checksums via `https://equinox.outfight.studio` or GitHub Releases) are governed by the following simple terms:

| Plan | Price | Who It Is For | Terms |
|---|---|---|---|
| **Community / Personal** | **Free** | Strictly non-commercial personal projects, hobbyists, students, academic research, open-source maintainers, or anyone compiling from source | Full features, zero telemetry by default, no time limit |
| **Individual Pro** | **US$ 39 / year** | Individual developers using official pre-built binaries for paid or commercial work (1 named developer) | 12 months of official binary updates + **perpetual fallback** on every official release published on or before `updates_until` + offline Ed25519 key (zero phone-home) |
| **Company** | **US$ 99 / seat / year** | Companies and teams using official pre-built binaries for commercial work (1 seat per active user) | Commercial team license, corporate invoices & tax receipts, 12 months of official binary updates + **perpetual fallback** per seat on releases published on or before `updates_until` + offline Ed25519 keys |

## 3. Perpetual Fallback Guarantee

When you purchase an **Individual Pro** or **Company** commercial binary license:
- You receive a cryptographically signed **offline Ed25519 license key** (`EQX1.<payload>.<signature>`).
- Equinox verifies your key **100% offline** using `ed25519-dalek` strict verification — zero license servers, zero telemetry beacons, zero remote kill switches.
- If you choose not to renew after 12 months, **you keep perpetual rights** to use every official Equinox binary released on or before your `updates_until` date forever.

## 4. Activating a License Key (Without Exposing It in Process Arguments)

```bash
# Recommended (avoids shell history / process list exposure):
equinox license activate --file ./equinox.key
# Or via stdin:
printf '%s\n' "$EQUINOX_KEY" | equinox license activate --stdin
# Check offline standing:
equinox license status
```

Purchase or manage commercial binary licenses at: https://equinox.outfight.studio/#pricing

Questions or volume licensing (20+ seats): licensing@outfight.studio
