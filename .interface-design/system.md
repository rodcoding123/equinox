# Equinox v4.0 Studio — Interface Design System

## Direction & Intent
Calm, surgical multi-AI orchestration studio inspired by Maestri, macOS Liquid Glass, and Linear. Surfaces only live state and high-signal decisions in natural Brazilian Portuguese — zero exposed empty forms at rest, zero internal jargon (`RTK`, `PDCA`, `SSOT`, `File Leases`) on primary surfaces, and strict progressive disclosure through floating popovers, slide-over drawers, macOS-style Preferences modal, and a `Ctrl+K` Spotlight Command Palette.

## Palette Tokens (`web/src/index.css`)
- **Canvas:** `--eq-canvas: #fafafa` (architectural porcelain; `.st-canvas-shell` adds subtle `22px` dot-grid `rgba(0,0,0,0.10)`)
- **Surface:** `--eq-card: #ffffff`
- **Inset / Well:** `--eq-subtle: #f4f4f5`, `--eq-hover: #ededef`
- **Frosted Float:** `--eq-glass: rgba(255, 255, 255, 0.86)` with `backdrop-filter: saturate(180%) blur(20px)`
- **Ink Hierarchy (4 levels):** `--eq-ink-1: #111111`, `--eq-ink-2: #52525b`, `--eq-ink-3: #8a8a93`, `--eq-ink-4: #b4b4bc`
- **Hairlines:** `--eq-line: rgba(0, 0, 0, 0.075)`, `--eq-line-strong: rgba(0, 0, 0, 0.14)`
- **Primary Action:** Jet black `#111111` (`.eq-btn.primary`); single functional accent `--eq-blue: #0066ff` strictly for active animated cables, active presence dots, and live focus.
- **Desaturated Semantic Status:** Green `#15803d / #ecfdf5`, Amber `#b45309 / #fffbeb`, Red `#b91c1c / #fef2f2`.

## Depth, Radii & Layout
- **Depth strategy:** Whisper-quiet `1px` hairlines on static surfaces (`--eq-shadow: 0 1px 2px rgba(0,0,0,0.03)`); soft float elevation (`--eq-shadow-float: 0 12px 38px rgba(0,0,0,0.09)`) reserved strictly for floating topbar, Ombro HUD, popovers, drawers, and `Ctrl+K`.
- **Radii:** `--eq-r-sm: 8px` (inputs, buttons), `--eq-r-md: 12px` (grouped containers), `--eq-r-lg: 16px` (panels, canvas, drawers), `--eq-r-pill: 999px` (floating top pill nav, status dots, switches).
- **Information Architecture:** Centered `960px` container beneath a 48px floating frosted pill navbar with **3 views only** (`Agora`, `Fluxo`, `Saúde`) + `Ctrl+K`, `GPU ativa` pill, `Celular (QR)`, and `Ajustes`.

## Reusable Studio Patterns
- `.st-float-bar`: Floating centered frosted pill navigation bar.
- `.st-strip` + `.st-strip-cell`: Unified multi-column hairline strip (4-engine pulse strip on `Agora`; 3-KPI strip on `Saúde`) with `4px` `.st-track` progress bars.
- `.st-panel` + `.st-row`: macOS/Linear hairline list rows (`clickable` slides open a `.st-drawer`).
- `.st-spotlight`: Single high-contrast `#111111` banner reserved for top actionable savings opportunity.
- `.st-canvas-shell` + `.st-node-card` + `.st-cable-animated`: Architectural dot-grid spatial graph with SVG cubic-bezier dashed cables (`Fluxo`).
- `.st-ombro-wrap` + `.st-ombro-pill` + `.st-ombro-popover`: Bottom-right floating local-GPU Ombro companion HUD.
- `.st-backdrop` + `.st-drawer` / `.st-modal` + `.st-prefs-grid`: Slide-over detail drawers and 2-column macOS Preferences sheet (`Ajustes`).
- `.st-qr-box` + `.st-clamp-2`: Responsive QR SVG framing and 2-line preview clamping.
