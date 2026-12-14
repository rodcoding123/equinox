# Equinox Interface Design System

## Direction & Intent
Apple-inspired ceramic light control hub built for everyday clarity without sacrificing multi-provider orchestration power. Feels calm, legible, and instantaneous—like macOS System Settings paired with Spotlight and Apple Notes—written in natural Brazilian Portuguese with technical details tucked inside collapsed "Opções avançadas" disclosures.

## Palette Tokens (`web/src/index.css`)
- **Canvas:** `--eq-canvas: #f5f5f7`
- **Card Surface:** `--eq-card: #ffffff`
- **Inset / Subtle Well:** `--eq-subtle: #f2f2f5`, `--eq-hover: #ebebf0`
- **Frosted Header:** `--eq-glass: rgba(255, 255, 255, 0.84)` with `backdrop-filter: saturate(180%) blur(20px)`
- **Ink Hierarchy (4 levels):** `--eq-ink-1: #1d1d1f`, `--eq-ink-2: #515154`, `--eq-ink-3: #86868b`, `--eq-ink-4: #aeaeb2`
- **Borders:** `--eq-line: rgba(0, 0, 0, 0.07)`, `--eq-line-strong: rgba(0, 0, 0, 0.13)`
- **Single Brand Accent:** `--eq-blue: #0071e3` (hover `#0077ed`, soft tint `rgba(0, 113, 227, 0.1)`)
- **Semantic Status:** Green `#1e8e3e / #eaf7ee` (Connected / Free Local), Amber `#b25900 / #fff4e5` (Progress / Tight Fit), Red `#c92a2a / #fdecec` (Error)

## Depth & Geometry
- **Depth strategy:** Subtle soft shadows (`0 1px 2px rgba(0,0,0,0.03), 0 6px 20px rgba(0,0,0,0.035)`) + ultra-thin hairline borders. No heavy drop shadows, no decorative gradients.
- **Radii:** `--eq-r-sm: 10px` (segmented controls), `--eq-r-md: 14px` (inputs, grouped rows), `--eq-r-lg: 18px` (cards), `--eq-r-pill: 999px` (buttons, tabs, badges, switches).
- **Layout:** Sticky 60px frosted top bar with centered 4-tab pill nav (`Início`, `Minhas IAs`, `Tarefas`, `Memória`), centered `920px` breathing container.

## Typography & Spacing
- **Font:** Apple System Sans (`-apple-system, BlinkMacSystemFont, 'SF Pro Display', 'SF Pro Text', 'Segoe UI', system-ui, sans-serif`); monospace (`--eq-mono`) strictly for paths, diffs, and tabular percentages.
- **Base spacing unit:** `4px` (`8 / 12 / 16 / 20 / 24 / 32px`).

## Reusable Component Patterns
- `.eq-card`: Primary content card (`22px 24px` padding, `18px` radius).
- `.eq-settings-group` + `.eq-settings-row`: macOS Settings grouped rows with icon badge, title, helper hint, and single primary action.
- `.eq-seg` + `.eq-seg-btn`: Custom Apple segmented control (replaces native `<select>`).
- `.eq-switch`: iOS toggle switch (`44x26px`, `#34c759` active).
- `.eq-bm-grid` + `.eq-bm-bar`: Compact horizontal benchmark comparison bars inside model recommendation cards.
- `.eq-disclosure-btn`: Collapsed-by-default developer options drawer.
