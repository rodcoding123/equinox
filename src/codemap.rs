use anyhow::{Result, anyhow};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;
use walkdir::WalkDir;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodeSymbol {
    pub file: String,
    pub line: usize,
    pub kind: String,
    pub name: String,
    pub signature: String,
    pub snippet: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodeMapSummary {
    pub repo_path: String,
    pub map_path: String,
    pub files_scanned: usize,
    pub symbols_indexed: usize,
    pub routes_found: usize,
    pub markdown_preview: String,
    pub duration_ms: u64,
}

const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".output",
    ".venv",
    "venv",
    "__pycache__",
    ".equinox",
    ".godot",
    "Intermediate",
    "Binaries",
    "DerivedDataCache",
    "Saved",
];

fn is_source_ext(ext: &str) -> bool {
    matches!(
        ext,
        "rs" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "vue" | "py" | "go" | "gd" | "cpp" | "cc" | "h" | "hpp" | "cs"
    )
}

fn symbol_patterns() -> &'static [(Regex, &'static str)] {
    static PATS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    PATS.get_or_init(|| {
        vec![
            (Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(), "fn"),
            (Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:struct|enum|trait)\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(), "type"),
            (Regex::new(r"^\s*export\s+(?:default\s+)?(?:async\s+)?function\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(), "fn"),
            (Regex::new(r"^\s*export\s+(?:interface|type|class|enum)\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(), "type"),
            (Regex::new(r"^\s*export\s+const\s+([A-Za-z_][A-Za-z0-9_]*)\s*=").unwrap(), "const"),
            (Regex::new(r"^\s*(?:async\s+)?def\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(), "fn"),
            (Regex::new(r"^\s*class\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(), "class"),
            (Regex::new(r"^\s*func\s+(?:\([^)]*\)\s*)?([A-Za-z_][A-Za-z0-9_]*)").unwrap(), "fn"),
            (Regex::new(r#"route\(\s*"(/[^"]+)""#).unwrap(), "route"),
        ]
    })
}

fn scan_repo_symbols(repo_path: &Path, include_snippets: bool) -> Result<(usize, Vec<CodeSymbol>)> {
    if !repo_path.is_dir() {
        return Err(anyhow!("Diretório não encontrado: {}", repo_path.display()));
    }
    let pats = symbol_patterns();
    let mut files_scanned = 0usize;
    let mut out = Vec::new();

    for entry in WalkDir::new(repo_path)
        .max_depth(8)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            let name = e.file_name().to_str().unwrap_or("");
            !(e.file_type().is_dir() && SKIP_DIRS.contains(&name))
        })
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let ext = entry
            .path()
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        if !is_source_ext(&ext) {
            continue;
        }
        let meta_len = entry.metadata().map(|m| m.len()).unwrap_or(0);
        if meta_len == 0 || meta_len > 350_000 {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        files_scanned += 1;
        let rel = entry
            .path()
            .strip_prefix(repo_path)
            .unwrap_or(entry.path())
            .to_string_lossy()
            .replace('\\', "/");

        let lines: Vec<&str> = content.lines().collect();
        for (idx, line) in lines.iter().enumerate() {
            if line.len() > 260 {
                continue;
            }
            for (re, kind) in pats {
                if let Some(cap) = re.captures(line) {
                    if let Some(m) = cap.get(1) {
                        let name = m.as_str().to_string();
                        if name.len() < 2 {
                            continue;
                        }
                        let sig: String = line.trim().chars().take(110).collect();
                        let snippet = if include_snippets {
                            let end = (idx + 4).min(lines.len());
                            let body = lines[idx..end]
                                .iter()
                                .enumerate()
                                .map(|(o, l)| format!("{}: {l}", idx + o + 1))
                                .collect::<Vec<_>>()
                                .join("\n");
                            Some(body)
                        } else {
                            None
                        };
                        out.push(CodeSymbol {
                            file: rel.clone(),
                            line: idx + 1,
                            kind: (*kind).to_string(),
                            name,
                            signature: sig,
                            snippet,
                        });
                        break;
                    }
                }
            }
        }
        if files_scanned >= 500 || out.len() >= 4000 {
            break;
        }
    }

    Ok((files_scanned, out))
}

/// Deterministic Rust code cartographer (<150ms, 0 GPU): writes a compact `.equinox/map.md`
/// eliminating the 30k-50k token blind-exploration phase at the start of AI coding sessions.
pub fn build_code_map(repo_path: &str) -> Result<CodeMapSummary> {
    let t0 = std::time::Instant::now();
    let root = Path::new(repo_path);
    let (files_scanned, symbols) = scan_repo_symbols(root, false)?;

    let mut routes: Vec<&CodeSymbol> = Vec::new();
    let mut by_file: BTreeMap<&str, Vec<&CodeSymbol>> = BTreeMap::new();
    for s in &symbols {
        if s.kind == "route" {
            routes.push(s);
        } else {
            by_file.entry(&s.file).or_default().push(s);
        }
    }

    let project_name = root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("Projeto");
    let mut md = format!(
        "# Code Map — {project_name}\n_Gerado pelo Equinox Cartographer ({files_scanned} arquivos · {} símbolos · {} rotas). Use `file:linha` direto sem ler arquivos inteiros._\n\n",
        symbols.len(),
        routes.len()
    );

    if !routes.is_empty() {
        md.push_str("## Rotas / Endpoints\n");
        for r in routes.iter().take(60) {
            md.push_str(&format!("- `{}` → `{}:{}`\n", r.name, r.file, r.line));
        }
        md.push('\n');
    }

    md.push_str("## Símbolos por Arquivo\n");
    for (file, syms) in by_file.iter().take(120) {
        let compact: Vec<String> = syms
            .iter()
            .take(16)
            .map(|s| format!("`{}` (L{})", s.name, s.line))
            .collect();
        md.push_str(&format!("- **{file}**: {}\n", compact.join(", ")));
    }

    let map_dir = root.join(".equinox");
    std::fs::create_dir_all(&map_dir)?;
    let map_path = map_dir.join("map.md");
    std::fs::write(&map_path, &md)?;

    let preview: String = md.chars().take(1800).collect();
    Ok(CodeMapSummary {
        repo_path: repo_path.to_string(),
        map_path: map_path.to_string_lossy().replace('\\', "/"),
        files_scanned,
        symbols_indexed: symbols.len(),
        routes_found: routes.len(),
        markdown_preview: preview,
        duration_ms: t0.elapsed().as_millis() as u64,
    })
}

/// Surgical symbol search (Serena-style): returns exact `file:line`, signature, and 4-line context
/// so Claude/Codex/Gemini jump straight to the target lines without reading 1,000-line files.
pub fn find_symbols(repo_path: &str, query: &str, limit: usize) -> Result<Vec<CodeSymbol>> {
    let root = Path::new(repo_path);
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return Err(anyhow!("Informe um nome de função, struct, rota ou termo."));
    }
    let (_, all) = scan_repo_symbols(root, true)?;
    let mut scored: Vec<(i32, CodeSymbol)> = all
        .into_iter()
        .filter_map(|s| {
            let nl = s.name.to_ascii_lowercase();
            let fl = s.file.to_ascii_lowercase();
            let sl = s.signature.to_ascii_lowercase();
            let score = if nl == q {
                100
            } else if nl.starts_with(&q) {
                75
            } else if nl.contains(&q) {
                55
            } else if sl.contains(&q) {
                35
            } else if fl.contains(&q) {
                20
            } else {
                0
            };
            if score > 0 { Some((score, s)) } else { None }
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.file.cmp(&b.1.file)));
    Ok(scored
        .into_iter()
        .take(limit.clamp(1, 30))
        .map(|(_, s)| s)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codemap_builds_markdown_and_finds_symbols_accurately() {
        let dir = std::env::temp_dir().join(format!("equinox_map_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("src/billing.rs"),
            "pub struct InvoiceTotal { pub cents: i64 }\npub async fn compute_invoice_total(cents: i64) -> i64 { cents }\n",
        )
        .unwrap();

        let summary = build_code_map(&dir.to_string_lossy()).unwrap();
        assert_eq!(summary.files_scanned, 1);
        assert!(summary.symbols_indexed >= 2);
        assert!(Path::new(&summary.map_path).is_file());

        let hits = find_symbols(&dir.to_string_lossy(), "compute_invoice", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "compute_invoice_total");
        assert_eq!(hits[0].line, 2);
        assert!(hits[0].snippet.as_deref().unwrap_or("").contains("compute_invoice_total"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
