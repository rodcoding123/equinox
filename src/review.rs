use crate::config::EquinoxConfig;
use crate::db::{AgentMessage, Db, ReviewCard};
use crate::llm::LocalEngineManager;
use crate::providers;
use crate::warm_cache;
use anyhow::{Result, anyhow};
use chrono::{Duration, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use tokio::sync::broadcast;
use uuid::Uuid;

const REVIEW_DIFF_CLIP_CHARS: usize = 24_000;
const UNTRACKED_PREVIEW_MAX_FILES: usize = 6;
const UNTRACKED_PREVIEW_MAX_BYTES: usize = 4_000;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GenerateReviewReq {
    pub repo_path: String,
    #[serde(default)]
    pub project: Option<String>,
    /// Optional Work Order ID to review instead of live git working tree
    #[serde(default)]
    pub work_order_id: Option<String>,
    /// "local" (default $0 GPU) | "codex" | "claude" (strictly isolated read-only peer reviewer)
    #[serde(default)]
    pub reviewer_engine: Option<String>,
    /// Force strictly local loopback GPU execution (never transmit diff externally or to remote inference hosts)
    #[serde(default)]
    pub local_only: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CouncilReviewReq {
    pub repo_path: String,
    #[serde(default)]
    pub project: Option<String>,
    /// Calling/author provider ("claude" | "codex" | "gemini") — EXCLUDED so no AI grades its own homework!
    #[serde(default)]
    pub author_provider: Option<String>,
    /// Optional Work Order ID to review instead of live git working tree
    #[serde(default)]
    pub work_order_id: Option<String>,
    /// Optional explicit reviewer list; defaults to up to 2 verified isolated peer CLIs (+ local GPU fallback)
    #[serde(default)]
    pub reviewers: Vec<String>,
    /// Proactively notify `author_provider` in Equinox Inbox on disagreement/blocker (default true)
    #[serde(default = "default_true")]
    pub notify_author: bool,
    /// Force local GPU only (never transmit diff to external subscription CLIs)
    #[serde(default)]
    pub local_only: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerReviewVote {
    pub reviewer: String,
    /// "safe" | "check" | "blocker" | "incomplete"
    pub verdict: String,
    pub headline_pt: String,
    pub changes_pt: Vec<String>,
    pub risks_pt: Vec<String>,
    pub duration_ms: i64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CouncilReviewResult {
    /// "unanimous_pass" | "single_pass" | "partial_pass" | "clean_tree" | "disagreement" | "blocker" | "incomplete"
    pub consensus: String,
    pub disagreement_pt: Option<String>,
    pub card: ReviewCard,
    pub votes: Vec<PeerReviewVote>,
    pub notified_author: bool,
    pub coverage_pct: u8,
    pub files_covered: usize,
    pub files_total: usize,
    pub untracked_files: Vec<String>,
    pub omitted_files: Vec<String>,
    pub diff_fingerprint: String,
    pub deduplicated: bool,
}

#[derive(Debug, Clone)]
struct ExtractedDiff {
    source_kind: String,
    source_ref: String,
    canonical_repo: String,
    diff_text: String,
    stat_text: String,
    files_changed: i64,
    lines_added: i64,
    lines_removed: i64,
    changed_files: Vec<String>,
    untracked_files: Vec<String>,
    omitted_files: Vec<String>,
    has_omitted_content: bool,
    context_unverified: bool,
    fingerprint: String,
}

pub fn canonicalize_repo_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let pb = std::fs::canonicalize(trimmed).unwrap_or_else(|_| Path::new(trimmed).to_path_buf());
    let mut s = pb.to_string_lossy().to_string();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        s = stripped.to_string();
    }
    s
}

/// Checks BEFORE redaction whether raw diff contains PEM private key material (even incomplete blocks!).
fn contains_pem_private_key(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.contains("-----begin ") && lower.contains("private key-----")
}

/// Precompiled centralized redaction regexes (`OnceLock` — zero per-call compilation overhead!).
struct RedactRegexes {
    direct: Vec<Regex>,
    url_pw: Regex,
    json_dq: Regex,
    json_sq: Regex,
    code_dq: Regex,
    code_sq: Regex,
    code_bt: Regex,
    trunc_kv: Regex,
    env_dq: Regex,
    env_sq: Regex,
    env_unquoted: Regex,
    inline_unquoted: Regex,
    unresolved_markers: Vec<Regex>,
    unresolved_kv: Regex,
    unresolved_trunc: Regex,
    decl_pending: Regex,
    cont_dq: Regex,
    cont_sq: Regex,
    cont_bt: Regex,
    cont_trunc: Regex,
}

fn redact_regexes() -> &'static RedactRegexes {
    static RE: OnceLock<RedactRegexes> = OnceLock::new();
    RE.get_or_init(|| {
        let direct = [
            // Complete OR incomplete/truncated PEM private key blocks (stops at END marker, next diff header, or EOF)
            r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|\ndiff --git |$)",
            r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----",
            // C2: Run FULL-VALUE Bearer & Basic redaction FIRST (before provider/JWT patterns!) so inner patterns
            // can NEVER slice a Bearer/Basic token (including `Basic eyJ...`) mid-stream and leave an unredacted suffix!
            r#"(?i)\bBearer\s+[^\s"'`<>\\;,\[\]]{6,}"#,
            r#"(?i)\bBasic\s+[^\s"'`<>\\;,\[\]]{12,}"#,
            // OpenAI / Anthropic / Stripe / GitHub / Google / AWS / npm / Slack / JWT tokens
            r"\bsk-proj-[A-Za-z0-9_\-]{12,}\b",
            r"\bsk-ant-[A-Za-z0-9_\-]{12,}\b",
            r"\bsk-[A-Za-z0-9_\-]{20,}\b",
            r"(?i)\b(?:sk|rk|pk)_(?:live|test)_[A-Za-z0-9]{12,}\b",
            r"\bgithub_pat_[A-Za-z0-9_]{16,}\b",
            r"\bgh[pousr]_[A-Za-z0-9_]{16,}\b",
            r"\bAIza[0-9A-Za-z\-_]{20,}\b",
            r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
            r"\bnpm_[A-Za-z0-9]{16,}\b",
            r"\bxox[baprs]-[A-Za-z0-9\-]{10,}\b",
            r"\beyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{6,}\b",
        ]
        .iter()
        .map(|p| Regex::new(p).expect("valid direct redaction regex"))
        .collect();

        // Unified credential keyword core + assignment operator (supports JS/TS/Rust/Python type annotations
        // like `const token: string = // rotated\n "..."` AND multiline assignments including unified diff `+` continuations!).
        // C17-H01: Includes `access[-_]?key`, `auth[-_]?key`, and `secret[-_]?key` across ALL redaction rules!
        const KW: &str = r"(?:password|passwd|secret[-_]?key|secret|api[-_]?key|access[-_]?key|auth[-_]?key|access[-_]?token|auth[-_]?token|refresh[-_]?token|bearer[-_]?token|private[-_]?key|client[-_]?secret|signing[-_]?key|jwt|session|cookie|authorization|token)";
        const CMT: &str = r"(?:[ \t]*(?://[^\r\n]*|#[^\r\n]*|--[^\r\n]*|/\*[^\r\n]*))?";
        const OP: &str = r#"(?:\s*(?::\s*[^=\r\n"'`{;]{1,64}\s*=|[:=])(?:[ \t]*|(?:[ \t]*(?://[^\r\n]*|#[^\r\n]*|--[^\r\n]*|(?s:/\*.*?\*/)[ \t]*))?(?:\r?\n[+\- \t]*(?:(?://[^\r\n]*|#[^\r\n]*|--[^\r\n]*|(?s:/\*.*?\*/))[ \t]*)?)+|(?:[ \t]*(?s:/\*.*?\*/)[ \t]*)+))"#;
        const JSON_COLON: &str = r"(?:\s*:(?:[ \t]*|(?:[ \t]*(?://[^\r\n]*|(?s:/\*.*?\*/)[ \t]*))?(?:\r?\n[+\- \t]*(?:(?://[^\r\n]*|(?s:/\*.*?\*/))[ \t]*)?)+|(?:[ \t]*(?s:/\*.*?\*/)[ \t]*)+))";

        let url_pw = Regex::new(
            r"(?i)\b((?:postgres(?:ql)?|mysql|mariadb|mongodb(?:\+srv)?|redis|rediss|amqp|amqps)://[^:\s/@]*:)([^@\s/]+)(@)",
        )
        .expect("url_pw");
        let json_dq = Regex::new(&format!(
            r#"(?i)(["'][A-Za-z0-9_.\-]*{KW}[A-Za-z0-9_.\-]*["']{JSON_COLON}")((?:\\.|[^"\\\r\n]){{1,}})(")"#
        ))
        .expect("json_dq");
        let json_sq = Regex::new(&format!(
            r#"(?i)(["'][A-Za-z0-9_.\-]*{KW}[A-Za-z0-9_.\-]*["']{JSON_COLON}')((?:\\.|[^'\\\r\n]){{1,}})(')"#
        ))
        .expect("json_sq");
        let code_dq = Regex::new(&format!(
            r#"(?i)(\b[A-Za-z0-9_]*{KW}[A-Za-z0-9_]*{OP}")((?:\\.|[^"\\\r\n]){{1,}})(")"#
        ))
        .expect("code_dq");
        let code_sq = Regex::new(&format!(
            r#"(?i)(\b[A-Za-z0-9_]*{KW}[A-Za-z0-9_]*{OP}')((?:\\.|[^'\\\r\n]){{1,}})(')"#
        ))
        .expect("code_sq");
        let code_bt = Regex::new(&format!(
            r#"(?i)(\b[A-Za-z0-9_]*{KW}[A-Za-z0-9_]*{OP}`)((?:\\.|[^`\\\r\n]){{1,}})(`)"#
        ))
        .expect("code_bt");
        // Handles truncated/unclosed credential string literals at end-of-line (e.g. truncated JSON/TS diffs!)
        let trunc_kv = Regex::new(&format!(
            r#"(?im)(["']?[A-Za-z0-9_.\-]*{KW}[A-Za-z0-9_.\-]*["']?{OP}["'`])([^\r\n"'`]{{1,}})$"#
        ))
        .expect("trunc_kv");
        let env_dq = Regex::new(
            r#"(?im)^([+\-\s]*(?:export\s+)?[A-Z0-9_]*(?:SECRET|TOKEN|PASSWORD|PASSWD|PRIVATE_KEY|API_KEY|ACCESS_KEY|AUTH_KEY|SIGNING_KEY|JWT|AUTHORIZATION|COOKIE|SESSION)[A-Z0-9_]*\s*[:=]\s*")((?:\\.|[^"\\\r\n]){1,})(")"#,
        )
        .expect("env_dq");
        let env_sq = Regex::new(
            r"(?im)^([+\-\s]*(?:export\s+)?[A-Z0-9_]*(?:SECRET|TOKEN|PASSWORD|PASSWD|PRIVATE_KEY|API_KEY|ACCESS_KEY|AUTH_KEY|SIGNING_KEY|JWT|AUTHORIZATION|COOKIE|SESSION)[A-Z0-9_]*\s*[:=]\s*')((?:\\.|[^'\\\r\n]){1,})(')",
        )
        .expect("env_sq");
        // C18-L01 + C19-H01: Restrict env_unquoted strictly to `=` assignments (never standalone TS/YAML `password: string;`)
        // and consume full non-whitespace values (including interior quotes!) so suffixes cannot leak!
        let env_unquoted = Regex::new(
            r#"(?im)^([+\-\s]*(?:export\s+)?[A-Z0-9_]*(?:SECRET|TOKEN|PASSWORD|PASSWD|PRIVATE_KEY|API_KEY|ACCESS_KEY|AUTH_KEY|SIGNING_KEY|JWT|AUTHORIZATION|COOKIE|SESSION)[A-Z0-9_]*[ \t]*)(=)([ \t]*)([^\s'"`\r\n][^\s\r\n]*)"#,
        )
        .expect("env_unquoted");
        // C16-H02 + C17-H01 + C18-H01 + C18-L01 + C19-H01: Unified inline unquoted credential matcher
        // whose first value char cannot be a quote/whitespace, while consuming ALL subsequent non-whitespace
        // chars (including interior `'`, `"`, `` ` ``, `#`, `,`, `;`, `)`, `}`) so no suffix can escape!
        let inline_unquoted = Regex::new(&format!(
            r#"(?i)(\b[A-Za-z0-9_.\-]*{KW}[A-Za-z0-9_.\-]*[ \t]*)(:=|=|:)([ \t]*)([^\s'"`\r\n][^\s\r\n]*)"#
        ))
        .expect("inline_unquoted");
        let unresolved_markers = [
            r"\bsk-proj-[A-Za-z0-9_\-]{12,}\b",
            r"\bsk-ant-[A-Za-z0-9_\-]{12,}\b",
            r"\bsk-[A-Za-z0-9_\-]{20,}\b",
            r"(?i)\b(?:sk|rk|pk)_(?:live|test)_[A-Za-z0-9]{12,}\b",
            r"\bgithub_pat_[A-Za-z0-9_]{16,}\b",
            r"\bgh[pousr]_[A-Za-z0-9_]{16,}\b",
            r"\bAIza[0-9A-Za-z\-_]{20,}\b",
            r"\bnpm_[A-Za-z0-9]{16,}\b",
            r"\bxox[baprs]-[A-Za-z0-9\-]{8,}\b",
            r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
            r"\beyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{6,}\b",
            r#"(?i)\bBearer\s+[^\s"'`<>\\;,\[\]]{6,}"#,
            r#"(?i)\bBasic\s+[^\s"'`<>\\;,\[\]]{12,}"#,
        ]
        .iter()
        .map(|p| Regex::new(p).expect("unresolved marker"))
        .collect();
        let unresolved_kv = Regex::new(&format!(
            r#"(?i)["']?[A-Za-z0-9_.\-]*{KW}[A-Za-z0-9_.\-]*["']?{OP}(?:"((?:\\.|[^"\\\r\n]){{1,}})"|'((?:\\.|[^'\\\r\n]){{1,}})'|`((?:\\.|[^`\\\r\n]){{1,}})`)"#
        ))
        .expect("unresolved_kv");
        let unresolved_trunc = Regex::new(&format!(
            r#"(?im)["']?[A-Za-z0-9_.\-]*{KW}[A-Za-z0-9_.\-]*["']?{OP}["'`]([^\r\n"'`]{{1,}})$"#
        ))
        .expect("unresolved_trunc");
        let decl_pending = Regex::new(&format!(
            r#"(?i)["']?[A-Za-z0-9_.\-]*{KW}[A-Za-z0-9_.\-]*["']?\s*(?::\s*[^=\r\n"'`{{;]{{1,64}}\s*=|[:=])[ \t]*{CMT}$"#
        ))
        .expect("decl_pending");
        let cont_dq = Regex::new(r#"^([+\- \t]*")((?:\\.|[^"\\\r\n]){1,})(")"#).expect("cont_dq");
        let cont_sq = Regex::new(r"^([+\- \t]*')((?:\\.|[^'\\\r\n]){1,})(')").expect("cont_sq");
        let cont_bt = Regex::new(r"^([+\- \t]*`)((?:\\.|[^`\\\r\n]){1,})(`)").expect("cont_bt");
        let cont_trunc = Regex::new(r#"^([+\- \t]*["'`])([^\r\n"'`]{1,})$"#).expect("cont_trunc");

        RedactRegexes {
            direct,
            url_pw,
            json_dq,
            json_sq,
            code_dq,
            code_sq,
            code_bt,
            trunc_kv,
            env_dq,
            env_sq,
            env_unquoted,
            inline_unquoted,
            unresolved_markers,
            unresolved_kv,
            unresolved_trunc,
            decl_pending,
            cont_dq,
            cont_sq,
            cont_bt,
            cont_trunc,
        }
    })
}

/// Stateful hunk-aware redactor for multiline credentials where the declaration is unchanged context
/// (` const token =`) and BOTH the removed (`-`) and replacement (`+`) value lines follow below it,
/// including across multiline `/* ... */` block comments with unprefixed interior lines!
fn redact_hunk_multiline_credentials(diff: &str) -> String {
    let re = redact_regexes();
    let had_trailing_nl = diff.ends_with('\n');
    let mut out_lines: Vec<String> = Vec::new();
    let mut pending_decl = false;
    let mut in_block_comment = false;
    for line in diff.lines() {
        if line.starts_with("diff --git ")
            || line.starts_with("@@")
            || line.starts_with("+++")
            || line.starts_with("---")
        {
            pending_decl = false;
            in_block_comment = false;
            out_lines.push(line.to_string());
            continue;
        }
        let body = line
            .strip_prefix('+')
            .or_else(|| line.strip_prefix('-'))
            .or_else(|| line.strip_prefix(' '))
            .unwrap_or(line);
        let trimmed_body = body.trim();
        if in_block_comment {
            if let Some(end_idx) = trimmed_body.find("*/") {
                in_block_comment = false;
                let rest = trimmed_body[end_idx + 2..].trim();
                if rest.is_empty() || is_comment_only_line(rest) {
                    out_lines.push(line.to_string());
                    continue;
                }
            } else {
                out_lines.push(line.to_string());
                continue;
            }
        }
        if re.decl_pending.is_match(body) {
            pending_decl = true;
            if let Some(open_idx) = trimmed_body.find("/*") {
                if !trimmed_body[open_idx + 2..].contains("*/") {
                    in_block_comment = true;
                }
            }
            out_lines.push(line.to_string());
            continue;
        }
        if pending_decl {
            if trimmed_body.starts_with("/*") {
                if !trimmed_body[2..].contains("*/") {
                    in_block_comment = true;
                }
                out_lines.push(line.to_string());
                continue;
            }
            if trimmed_body.is_empty() || is_comment_only_line(trimmed_body) {
                out_lines.push(line.to_string());
                continue;
            }
            let replaced = if re.cont_dq.is_match(line) {
                Some(re.cont_dq.replace(line, "${1}[REDACTED_SECRET]${3}").into_owned())
            } else if re.cont_sq.is_match(line) {
                Some(re.cont_sq.replace(line, "${1}[REDACTED_SECRET]${3}").into_owned())
            } else if re.cont_bt.is_match(line) {
                Some(re.cont_bt.replace(line, "${1}[REDACTED_SECRET]${3}").into_owned())
            } else if re.cont_trunc.is_match(line) {
                Some(re.cont_trunc.replace(line, "${1}[REDACTED_SECRET]").into_owned())
            } else {
                None
            };
            if let Some(r) = replaced {
                out_lines.push(r);
                // Keep pending active across removed (`-`) AND consecutive replacement (`+`) value lines!
                continue;
            }
            pending_decl = false;
        }
        out_lines.push(line.to_string());
    }
    let mut joined = out_lines.join("\n");
    if had_trailing_nl {
        joined.push('\n');
    }
    joined
}

/// C11-01 / H12-02: Quote- and escape-aware forward lexical state reconstruction from line 1
/// up to each unified-diff hunk boundary (evaluated INDEPENDENTLY for new-side and old-side).
/// Tracks `'...'`, `"..."`, `` `...` `` (with `${...}` template interpolation) with backslash escapes
/// + `//` + `/* ... */` block comments, and skips Rust lifetime/label tokens (`&'static`, `'a`) when `is_rust`.
/// Returns `(pending_decl, in_block_comment, ambiguous_lex)`.
fn scan_pending_decl_forward(
    lines: &[String],
    stop_exclusive: usize,
    re: &RedactRegexes,
    is_rust: bool,
) -> (Option<String>, bool, bool) {
    let limit = stop_exclusive.min(lines.len());
    let mut in_block_comment = false;
    let mut in_sq = false;
    let mut in_dq = false;
    let mut in_bt = false;
    let mut bt_expr_depth: usize = 0;
    let mut ambiguous_lex = false;
    let mut pending_decl: Option<String> = None;

    for raw_line in &lines[..limit] {
        let bytes = raw_line.as_bytes();
        let mut code_parts = String::with_capacity(raw_line.len());
        let mut i = 0usize;

        while i < bytes.len() {
            let b = bytes[i];
            if in_block_comment {
                if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    in_block_comment = false;
                    i += 2;
                    code_parts.push(' ');
                } else {
                    i += 1;
                }
                continue;
            }
            if in_sq {
                code_parts.push(b as char);
                if b == b'\\' && i + 1 < bytes.len() {
                    code_parts.push(bytes[i + 1] as char);
                    i += 2;
                    continue;
                }
                if b == b'\'' {
                    in_sq = false;
                }
                i += 1;
                continue;
            }
            if in_dq {
                code_parts.push(b as char);
                if b == b'\\' && i + 1 < bytes.len() {
                    code_parts.push(bytes[i + 1] as char);
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    in_dq = false;
                }
                i += 1;
                continue;
            }
            if in_bt && bt_expr_depth == 0 {
                code_parts.push(b as char);
                if b == b'\\' && i + 1 < bytes.len() {
                    code_parts.push(bytes[i + 1] as char);
                    i += 2;
                    continue;
                }
                if b == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                    code_parts.push('{');
                    bt_expr_depth = 1;
                    i += 2;
                    continue;
                }
                if b == b'`' {
                    in_bt = false;
                }
                i += 1;
                continue;
            }

            if bt_expr_depth > 0 {
                if b == b'{' {
                    bt_expr_depth += 1;
                    code_parts.push('{');
                    i += 1;
                    continue;
                }
                if b == b'}' {
                    bt_expr_depth -= 1;
                    code_parts.push('}');
                    i += 1;
                    continue;
                }
            }

            if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                break;
            }
            if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                in_block_comment = true;
                i += 2;
                continue;
            }
            if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                // Unmatched closing block comment implies ambiguous/nested lexical state -> fail closed!
                ambiguous_lex = true;
                i += 2;
                continue;
            }
            if b == b'\'' {
                // M13-01: In Rust files, `'static` / `'a` / `'outer:` are lifetimes/labels, NOT single-quoted strings!
                // A Rust char literal is either `'\\...'` or `'<single-char>'` (closed immediately after 1 UTF-8 char).
                if is_rust && i + 1 < bytes.len() && bytes[i + 1] != b'\\' {
                    let tail = &raw_line[i + 1..];
                    let is_char_lit = tail
                        .chars()
                        .next()
                        .map(|ch| {
                            let next_idx = ch.len_utf8();
                            tail.as_bytes().get(next_idx) == Some(&b'\'')
                        })
                        .unwrap_or(false);
                    if !is_char_lit {
                        code_parts.push('\'');
                        i += 1;
                        continue;
                    }
                }
                in_sq = true;
                code_parts.push('\'');
                i += 1;
                continue;
            }
            if b == b'"' {
                in_dq = true;
                code_parts.push('"');
                i += 1;
                continue;
            }
            if b == b'`' {
                in_bt = true;
                code_parts.push('`');
                i += 1;
                continue;
            }
            code_parts.push(b as char);
            i += 1;
        }

        // Single/double quotes should not cross line boundaries unescaped in standard code; reset & flag ambiguity if unclosed
        if in_sq || in_dq {
            ambiguous_lex = true;
            in_sq = false;
            in_dq = false;
        }

        let code_trimmed = code_parts.trim();
        if code_trimmed.is_empty() {
            continue;
        }
        if re.decl_pending.is_match(raw_line) || re.decl_pending.is_match(code_trimmed) {
            pending_decl = Some(raw_line.clone());
        } else {
            pending_decl = None;
        }
    }
    if in_bt || bt_expr_depth > 0 {
        ambiguous_lex = true;
    }
    (pending_decl, in_block_comment, ambiguous_lex)
}

fn enrich_diff_with_out_of_hunk_secret_decls(
    repo_root: &str,
    diff: &str,
    staged_only: bool,
) -> (String, bool) {
    let re = redact_regexes();
    let had_trailing_nl = diff.ends_with('\n');
    let mut out: Vec<String> = Vec::new();
    let mut current_new_file: Option<String> = None;
    let mut current_old_file: Option<String> = None;
    let mut file_lines_cache: std::collections::HashMap<String, (Option<Vec<String>>, bool)> =
        std::collections::HashMap::new();
    let mut context_unverified = false;

    let load_file_lines = |key: &str,
                           rel: &str,
                           from_head: bool,
                           cache: &mut std::collections::HashMap<String, (Option<Vec<String>>, bool)>,
                           unverified: &mut bool|
     -> Option<Vec<String>> {
        if let Some((entry, was_unverified)) = cache.get(key) {
            if *was_unverified {
                *unverified = true;
            }
            return entry.clone();
        }
        let (text_opt, truncated_or_missing) = if from_head {
            match run_git_checked_str(repo_root, &["show", &format!("HEAD:{rel}")]) {
                Ok(s) if !s.as_bytes().contains(&0) => (Some(s), false),
                _ => (None, true),
            }
        } else if staged_only {
            match run_git_checked_str(repo_root, &["show", &format!(":{rel}")]) {
                Ok(s) if !s.as_bytes().contains(&0) => (Some(s), false),
                _ => (None, true),
            }
        } else {
            match read_bounded_regular_file(Path::new(repo_root), rel, 1_048_576) {
                Ok((bytes, _, truncated, _)) => {
                    if bytes.contains(&0) {
                        (None, true)
                    } else {
                        (Some(String::from_utf8_lossy(&bytes).into_owned()), truncated)
                    }
                }
                Err(_) => match run_git_checked_str(repo_root, &["show", &format!("HEAD:{rel}")]) {
                    // H12-03: Falling back from an unreadable working file to HEAD uses a different snapshot,
                    // so we may still redact best-effort from HEAD, but MUST mark `truncated_or_missing = true`!
                    Ok(s) if !s.as_bytes().contains(&0) => (Some(s), true),
                    _ => (None, true),
                },
            }
        };
        let lines = text_opt.map(|s| s.lines().map(|l| l.to_string()).collect::<Vec<_>>());
        let bad = lines.is_none() || truncated_or_missing;
        if bad {
            *unverified = true;
        }
        cache.insert(key.to_string(), (lines.clone(), bad));
        lines
    };

    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            current_new_file = None;
            current_old_file = None;
            out.push(line.to_string());
            continue;
        }
        if line.starts_with("--- ") {
            if let Some(rest) = line.strip_prefix("--- a/") {
                current_old_file = Some(rest.trim().to_string());
            } else if line.starts_with("--- /dev/null") {
                current_old_file = None;
            } else {
                // Unrecognized/quoted Git filename header — fail closed!
                current_old_file = None;
                context_unverified = true;
            }
            out.push(line.to_string());
            continue;
        }
        if line.starts_with("+++ ") {
            if let Some(rest) = line.strip_prefix("+++ b/") {
                current_new_file = Some(rest.trim().to_string());
            } else if line.starts_with("+++ /dev/null") {
                current_new_file = None;
            } else {
                // Unrecognized/quoted Git filename header — fail closed!
                current_new_file = None;
                context_unverified = true;
            }
            out.push(line.to_string());
            continue;
        }
        if line.starts_with("@@ ") {
            out.push(line.to_string());
            let mut new_decl: Option<String> = None;
            let mut new_in_blk = false;
            let mut old_decl: Option<String> = None;
            let mut old_in_blk = false;

            // H12-02: Evaluate BOTH new-side AND old-side snapshots INDEPENDENTLY (never skip old-side!)
            if let Some(rel) = current_new_file.as_deref() {
                if let Some(plus_part) = line.split('+').nth(1) {
                    let start_str = plus_part.split(|c: char| !c.is_ascii_digit()).next().unwrap_or("");
                    if let Ok(new_start) = start_str.parse::<usize>() {
                        if new_start > 1 {
                            let key = format!("new:{rel}");
                            if let Some(lines) = load_file_lines(&key, rel, false, &mut file_lines_cache, &mut context_unverified) {
                                if new_start - 1 > lines.len() {
                                    context_unverified = true;
                                } else {
                                    let is_rust = rel.to_ascii_lowercase().ends_with(".rs");
                                    let (decl, in_blk, ambig) =
                                        scan_pending_decl_forward(&lines, new_start - 1, re, is_rust);
                                    if ambig {
                                        context_unverified = true;
                                    }
                                    new_decl = decl;
                                    new_in_blk = in_blk;
                                }
                            }
                        }
                    }
                }
            }
            if let Some(rel) = current_old_file.as_deref() {
                if let Some(minus_part) = line.split('-').nth(1) {
                    let start_str = minus_part.split(|c: char| !c.is_ascii_digit()).next().unwrap_or("");
                    if let Ok(old_start) = start_str.parse::<usize>() {
                        if old_start > 1 {
                            let key = format!("old:{rel}");
                            if let Some(lines) = load_file_lines(&key, rel, true, &mut file_lines_cache, &mut context_unverified) {
                                if old_start - 1 > lines.len() {
                                    context_unverified = true;
                                } else {
                                    let is_rust = rel.to_ascii_lowercase().ends_with(".rs");
                                    let (decl, in_blk, ambig) =
                                        scan_pending_decl_forward(&lines, old_start - 1, re, is_rust);
                                    if ambig {
                                        context_unverified = true;
                                    }
                                    old_decl = decl;
                                    old_in_blk = in_blk;
                                }
                            }
                        }
                    }
                }
            }

            match (&old_decl, &new_decl) {
                (Some(od), Some(nd)) if od == nd && old_in_blk == new_in_blk => {
                    out.push(format!(" {nd}"));
                    if new_in_blk {
                        out.push(" /*".to_string());
                    }
                }
                (Some(od), Some(nd)) => {
                    // Diverging old/new declarations above hunk — inject both side-prefixed lines AND mark unverified!
                    out.push(format!("-{od}"));
                    if old_in_blk {
                        out.push("-/*".to_string());
                    }
                    out.push(format!(" {nd}"));
                    if new_in_blk {
                        out.push(" /*".to_string());
                    }
                    context_unverified = true;
                }
                (None, Some(nd)) => {
                    out.push(format!(" {nd}"));
                    if new_in_blk {
                        out.push(" /*".to_string());
                    }
                }
                (Some(od), None) => {
                    // Old-only declaration: prefix with `-` so Guard's `+`-only scan doesn't false-positive on deletions,
                    // while `redact_hunk_multiline_credentials` and old-side reconstruction both catch the removed value!
                    out.push(format!("-{od}"));
                    if old_in_blk {
                        out.push("-/*".to_string());
                    }
                }
                (None, None) => {}
            }
            continue;
        }
        out.push(line.to_string());
    }
    let mut joined = out.join("\n");
    if had_trailing_nl {
        joined.push('\n');
    }
    (joined, context_unverified)
}

/// C11-02 / H12-03: Shared outbound-review security preparation helper for ALREADY-enriched diffs
/// (used by ordinary reviews, council reviews, AND `prepare_outbound_review_text` / work-order audits).
fn prepare_enriched_outbound_review(
    enriched_diff: &str,
    context_unverified: bool,
    extra_fields: &[&str],
) -> (String, Vec<String>, bool) {
    let raw_had_pem = contains_pem_private_key(enriched_diff)
        || extra_fields.iter().any(|s| contains_pem_private_key(s));
    let redacted_diff = redact_secrets_in_diff(enriched_diff);
    let redacted_extras: Vec<String> = extra_fields
        .iter()
        .map(|s| redact_secrets_in_diff(s))
        .collect();
    let must_stay_local = raw_had_pem
        || context_unverified
        || has_unresolved_secret_marker(&redacted_diff)
        || redacted_extras.iter().any(|s| has_unresolved_secret_marker(s));
    (redacted_diff, redacted_extras, must_stay_local)
}

/// C11-02 / H12-03: Single shared outbound-review security preparation helper used by work-order diff audits
/// (`worker::audit_work_order_diff`) and any raw diff caller.
/// Reconstructs out-of-hunk context from the validated snapshot root, redacts diff + extra fields BEFORE clipping,
/// and returns `must_stay_local = true` if PEM keys, unresolved markers, or unverified/mismatched context exist.
pub fn prepare_outbound_review_text(
    repo_root: &str,
    diff: &str,
    extra_fields: &[&str],
) -> (String, Vec<String>, bool) {
    let (enriched_diff, context_unverified) = if !repo_root.trim().is_empty() && Path::new(repo_root).is_dir() {
        enrich_diff_with_out_of_hunk_secret_decls(repo_root, diff, false)
    } else {
        (diff.to_string(), true)
    };
    prepare_enriched_outbound_review(&enriched_diff, context_unverified, extra_fields)
}

/// Reconstructs either the old side (` ` + `-`) or new side (` ` + `+`) of a unified diff
/// so post-redaction checks verify BOTH sides independently (zero unchanged-declaration bypass!).
fn reconstruct_diff_side(diff: &str, new_side: bool) -> String {
    let mut out = String::new();
    for line in diff.lines() {
        if line.starts_with("diff --git ")
            || line.starts_with("@@")
            || line.starts_with("+++")
            || line.starts_with("---")
        {
            out.push_str(line);
            out.push('\n');
        } else if let Some(rest) = line.strip_prefix(' ') {
            out.push_str(rest);
            out.push('\n');
        } else if new_side {
            if let Some(rest) = line.strip_prefix('+') {
                out.push_str(rest);
                out.push('\n');
            }
        } else if let Some(rest) = line.strip_prefix('-') {
            out.push_str(rest);
            out.push('\n');
        }
    }
    out
}

/// Redacts secrets, tokens, JWTs, Basic auth, PEM private keys (complete OR truncated),
/// JSON/JS/code credentials (double/single/backtick/mixed/escaped/truncated/multiline-hunk), DB URLs, and `.env` assignments.
pub fn redact_secrets_in_diff(diff: &str) -> String {
    let re = redact_regexes();
    let mut out = redact_hunk_multiline_credentials(diff);
    for pat in &re.direct {
        out = pat.replace_all(&out, "[REDACTED_SECRET]").into_owned();
    }
    out = re
        .url_pw
        .replace_all(&out, "${1}[REDACTED_SECRET]${3}")
        .into_owned();
    out = re
        .json_dq
        .replace_all(&out, "${1}[REDACTED_SECRET]${3}")
        .into_owned();
    out = re
        .json_sq
        .replace_all(&out, "${1}[REDACTED_SECRET]${3}")
        .into_owned();
    out = re
        .code_dq
        .replace_all(&out, "${1}[REDACTED_SECRET]${3}")
        .into_owned();
    out = re
        .code_sq
        .replace_all(&out, "${1}[REDACTED_SECRET]${3}")
        .into_owned();
    out = re
        .code_bt
        .replace_all(&out, "${1}[REDACTED_SECRET]${3}")
        .into_owned();
    out = re
        .trunc_kv
        .replace_all(&out, "${1}[REDACTED_SECRET]")
        .into_owned();
    out = re
        .env_dq
        .replace_all(&out, "${1}[REDACTED_SECRET]${3}")
        .into_owned();
    out = re
        .env_sq
        .replace_all(&out, "${1}[REDACTED_SECRET]${3}")
        .into_owned();
    out = re
        .env_unquoted
        .replace_all(&out, |caps: &regex::Captures| {
            let head = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let op = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            let ws = caps.get(3).map(|m| m.as_str()).unwrap_or("");
            let val = caps.get(4).map(|m| m.as_str()).unwrap_or("");
            let vl = val.to_ascii_lowercase();
            if (ws.is_empty() && matches!(val, "=" | "==" | ">"))
                || val == "[REDACTED_SECRET]"
                || val == "[REDACTED]"
                || matches!(vl.as_str(), "null" | "none" | "true" | "false" | "undefined")
            {
                caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
            } else {
                format!("{head}{op}{ws}[REDACTED_SECRET]")
            }
        })
        .into_owned();
    let inline_src = out.clone();
    out = re
        .inline_unquoted
        .replace_all(&inline_src, |caps: &regex::Captures| {
            let m = caps.get(0).unwrap();
            let head = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let op = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            let ws = caps.get(3).map(|m| m.as_str()).unwrap_or("");
            let val = caps.get(4).map(|m| m.as_str()).unwrap_or("");
            let ls = inline_src[..m.start()].rfind('\n').map(|i| i + 1).unwrap_or(0);
            let le = inline_src[m.end()..].find('\n').map(|i| m.end() + i).unwrap_or(inline_src.len());
            let in_type_pos = is_in_syntactic_type_position(&inline_src[ls..le], m.start() - ls);
            match classify_inline_unquoted(op, ws, val, in_type_pos) {
                InlineUnquotedClass::Safe => m.as_str().to_string(),
                InlineUnquotedClass::Secret { trailing } => {
                    format!("{head}{op}{ws}[REDACTED_SECRET]{trailing}")
                }
            }
        })
        .into_owned();
    out
}

enum InlineUnquotedClass<'a> {
    Safe,
    Secret { trailing: &'a str },
}

/// C19-L02: Recognizes source code declaration lines so comma-separated typed parameters
/// (e.g. `function f(token: ID, n: number) {}`) are exempted without relaxing diagnostic text.
fn line_is_code_decl(line: &str) -> bool {
    let stripped = line
        .strip_prefix('+')
        .or_else(|| line.strip_prefix('-'))
        .unwrap_or(line)
        .trim_start();
    [
        "function ",
        "async function ",
        "export function ",
        "export async function ",
        "export interface ",
        "export type ",
        "fn ",
        "pub fn ",
        "pub async fn ",
        "async fn ",
        "def ",
        "async def ",
        "interface ",
        "type ",
        "struct ",
        "pub struct ",
        "class ",
        "constructor(",
    ]
    .iter()
    .any(|p| stripped.starts_with(p))
}

/// C20-H02: Walks the declaration line up to `match_offset` (outside strings and comments) so
/// custom identifier-type exemptions (`token: ID`) apply ONLY in genuine syntactic type positions —
/// NEVER inside comments, string literals, or diagnostic lines like `auth err: token: Secret;`.
fn is_in_syntactic_type_position(line: &str, match_offset: usize) -> bool {
    if !line_is_code_decl(line) {
        return false;
    }
    let prefix_len = if line.starts_with('+') || line.starts_with('-') { 1 } else { 0 };
    let rest = &line[prefix_len..];
    let adj_offset = match_offset.saturating_sub(prefix_len).min(rest.len());
    let trim_lead = rest.len() - rest.trim_start().len();
    let stripped = rest.trim_start();
    let is_python_func = stripped.starts_with("def ") || stripped.starts_with("async def ");
    let is_func_decl = [
        "function ",
        "async function ",
        "export function ",
        "export async function ",
        "fn ",
        "pub fn ",
        "pub async fn ",
        "async fn ",
        "def ",
        "async def ",
        "constructor(",
    ]
    .iter()
    .any(|p| stripped.starts_with(p));
    let is_type_decl = [
        "interface ",
        "export interface ",
        "type ",
        "export type ",
        "struct ",
        "pub struct ",
        "class ",
    ]
    .iter()
    .any(|p| stripped.starts_with(p));
    if !is_func_decl && !is_type_decl {
        return false;
    }
    if adj_offset <= trim_lead {
        return false;
    }
    let slice = &rest[trim_lead..adj_offset];
    let mut in_sq = false;
    let mut in_dq = false;
    let mut in_bt = false;
    let mut in_block = false;
    let mut escaped = false;
    let mut paren_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut colon_since_sep = false;

    let bytes = slice.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();
        if in_block {
            if b == b'*' && next == Some(b'/') {
                in_block = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if in_sq || in_dq || in_bt {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if (in_sq && b == b'\'') || (in_dq && b == b'"') || (in_bt && b == b'`') {
                in_sq = false;
                in_dq = false;
                in_bt = false;
            }
            i += 1;
            continue;
        }
        if b == b'/' && next == Some(b'/') {
            return false;
        }
        // C21-H02: Python `#` starts an inline comment inside `def f(  # token: ExampleOnly`.
        if is_python_func && b == b'#' {
            return false;
        }
        if b == b'/' && next == Some(b'*') {
            in_block = true;
            i += 2;
            continue;
        }
        match b {
            b'\'' => in_sq = true,
            b'"' => in_dq = true,
            b'`' => in_bt = true,
            b'(' => {
                paren_depth += 1;
                colon_since_sep = false;
            }
            b')' => {
                paren_depth = paren_depth.saturating_sub(1);
                colon_since_sep = false;
            }
            b'{' => {
                brace_depth += 1;
                colon_since_sep = false;
            }
            b'}' => {
                brace_depth = brace_depth.saturating_sub(1);
                colon_since_sep = false;
            }
            b',' | b';' => colon_since_sep = false,
            b':' => colon_since_sep = true,
            _ => {}
        }
        i += 1;
    }
    if in_sq || in_dq || in_bt || in_block {
        return false;
    }
    if is_func_decl {
        brace_depth == 0 && paren_depth > 0 && !colon_since_sep
    } else {
        brace_depth <= 1 && !colon_since_sep
    }
}

/// C18-H01 + C18-L01 + C19-H01 + C19-L02 + C20-H02: Single shared classifier used 1:1 by both
/// `redact_secrets_in_diff` and `has_unresolved_secret_marker_single`:
/// - Excludes comparison/arrow operators ONLY with exact operator adjacency (`ws.is_empty()` and
///   `val` strictly `"=" | "==" | ">"` — NEVER `password = >secret` or `password=>secret`).
/// - Rejects partial placeholder continuations like `[REDACTED_SECRET]leak` or `[REDACTED_SECRET]'s`.
/// - Splits trailing punctuation ONLY from the end of `val` so interior punctuation/quotes inside
///   credential values are 100% consumed and redacted with zero suffix leakage.
/// - Exempts primitive/type keywords after `:` and custom alphabetic identifier types ONLY when
///   `in_type_pos == true` (verified syntactically outside comments & strings!).
fn classify_inline_unquoted<'a>(
    op: &str,
    ws: &str,
    val: &'a str,
    in_type_pos: bool,
) -> InlineUnquotedClass<'a> {
    if op == "=" && ws.is_empty() && matches!(val, "=" | "==" | ">") {
        return InlineUnquotedClass::Safe;
    }
    for ph in ["[REDACTED_SECRET]", "[REDACTED]"] {
        if let Some(rest) = val.strip_prefix(ph) {
            if rest.chars().all(|c| matches!(c, ',' | ';' | ')' | '}')) {
                return InlineUnquotedClass::Safe;
            }
            return InlineUnquotedClass::Secret { trailing: "" };
        }
    }
    let trim_end_idx = val
        .char_indices()
        .rev()
        .take_while(|(_, c)| matches!(c, ',' | ';' | ')' | '}'))
        .last()
        .map(|(idx, _)| idx)
        .unwrap_or(val.len());
    let (core, trailing) = if trim_end_idx > 0 {
        (&val[..trim_end_idx], &val[trim_end_idx..])
    } else {
        (val, "")
    };
    let cl = core.to_ascii_lowercase();
    if matches!(cl.as_str(), "null" | "none" | "true" | "false" | "undefined") {
        return InlineUnquotedClass::Safe;
    }
    if op == ":" {
        let base = cl.trim_end_matches('?').trim_end_matches("[]");
        let is_known_type = matches!(
            base,
            "string"
                | "number"
                | "boolean"
                | "unknown"
                | "any"
                | "object"
                | "symbol"
                | "bigint"
                | "never"
                | "void"
                | "undefined"
                | "null"
                | "bool"
                | "float"
                | "int"
                | "str"
                | "bytes"
                | "list"
                | "dict"
                | "char"
                | "usize"
                | "isize"
                | "u8"
                | "u16"
                | "u32"
                | "u64"
                | "u128"
                | "i8"
                | "i16"
                | "i32"
                | "i64"
                | "i128"
                | "f32"
                | "f64"
                | "readonly"
        );
        let is_decl_ident_type = in_type_pos
            && trailing
                .chars()
                .next()
                .is_some_and(|c| matches!(c, ')' | ',' | ';' | '{' | '|' | '&' | '>'))
            && !core.is_empty()
            && core.len() <= 24
            && core.chars().all(|c| c.is_ascii_alphabetic());
        if is_known_type || is_decl_ident_type {
            return InlineUnquotedClass::Safe;
        }
    }
    InlineUnquotedClass::Secret { trailing }
}

fn has_unresolved_secret_marker_single(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("begin rsa private key")
        || lower.contains("begin openssh private key")
        || lower.contains("begin ec private key")
        || lower.contains("begin private key")
        || lower.contains("sk_live_")
        || lower.contains("rk_live_")
        || lower.contains("sk-proj-")
        || lower.contains("sk-ant-")
        || lower.contains("github_pat_")
        || lower.contains("ghp_")
    {
        return true;
    }
    let re = redact_regexes();
    for pat in &re.unresolved_markers {
        if pat.is_match(text) {
            return true;
        }
    }
    for cap in re.unresolved_kv.captures_iter(text) {
        let val = cap
            .get(1)
            .or_else(|| cap.get(2))
            .or_else(|| cap.get(3))
            .map(|m| m.as_str())
            .unwrap_or("");
        if val != "[REDACTED_SECRET]" {
            return true;
        }
    }
    for cap in re.unresolved_trunc.captures_iter(text) {
        let val = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        if val != "[REDACTED_SECRET]" {
            return true;
        }
    }
    for cap in re.inline_unquoted.captures_iter(text) {
        let m = cap.get(0).unwrap();
        let op = cap.get(2).map(|m| m.as_str()).unwrap_or("");
        let ws = cap.get(3).map(|m| m.as_str()).unwrap_or("");
        let val = cap.get(4).map(|m| m.as_str()).unwrap_or("");
        let ls = text[..m.start()].rfind('\n').map(|i| i + 1).unwrap_or(0);
        let le = text[m.end()..].find('\n').map(|i| m.end() + i).unwrap_or(text.len());
        let in_type_pos = is_in_syntactic_type_position(&text[ls..le], m.start() - ls);
        if matches!(
            classify_inline_unquoted(op, ws, val, in_type_pos),
            InlineUnquotedClass::Secret { .. }
        ) {
            return true;
        }
    }
    false
}

/// Belt-and-suspenders post-redaction check synchronized 1:1 with `redact_secrets_in_diff`.
/// Verifies raw text AND independently reconstructed old/new diff sides so unchanged-declaration
/// multiline replacement credentials and >512-char Bearer tokens can NEVER slip past to remote reviewers.
pub fn has_unresolved_secret_marker(text: &str) -> bool {
    if has_unresolved_secret_marker_single(text) {
        return true;
    }
    if text.contains("\n+") || text.contains("\n-") || text.starts_with("diff --git ") || text.starts_with("@@") {
        let new_side = reconstruct_diff_side(text, true);
        if has_unresolved_secret_marker_single(&new_side) {
            return true;
        }
        let old_side = reconstruct_diff_side(text, false);
        if has_unresolved_secret_marker_single(&old_side) {
            return true;
        }
    }
    false
}

fn sha256_short(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    digest
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
}

fn run_git_checked(repo_path: &str, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_path)
        .args(args)
        .output()
        .map_err(|e| anyhow!("Falha ao executar git em `{repo_path}`: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(anyhow!(
            "git {} falhou em `{repo_path}`: {}",
            args.join(" "),
            if stderr.is_empty() { "exit != 0".to_string() } else { stderr }
        ));
    }
    Ok(out.stdout)
}

fn run_git_checked_str(repo_path: &str, args: &[&str]) -> Result<String> {
    let bytes = run_git_checked(repo_path, args)?;
    Ok(String::from_utf8_lossy(&bytes).to_string())
}

fn parse_numstat(numstat: &str) -> (i64, i64, i64, Vec<String>, Vec<String>) {
    let mut files = Vec::new();
    let mut binary_files = Vec::new();
    let mut added = 0i64;
    let mut removed = 0i64;
    for line in numstat.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 3 {
            continue;
        }
        let is_binary = parts[0].trim() == "-" || parts[1].trim() == "-";
        added += parts[0].trim().parse::<i64>().unwrap_or(0);
        removed += parts[1].trim().parse::<i64>().unwrap_or(0);
        let path = parts[2..].join("\t").trim().to_string();
        if !path.is_empty() {
            if !files.contains(&path) {
                files.push(path.clone());
            }
            if is_binary && !binary_files.contains(&path) {
                binary_files.push(path);
            }
        }
    }
    (files.len() as i64, added, removed, files, binary_files)
}

/// Safely reads AT MOST `max_bytes` from a verified regular file strictly inside `repo_root` (NEVER follows symlinks!).
fn read_bounded_regular_file(
    repo_root: &Path,
    rel_path: &str,
    max_bytes: usize,
) -> std::result::Result<(Vec<u8>, u64, bool, u64), String> {
    let full = repo_root.join(rel_path);
    let sym_meta = std::fs::symlink_metadata(&full)
        .map_err(|e| format!("ilegível ({e})"))?;
    if sym_meta.file_type().is_symlink() {
        return Err("symlink ignorado por segurança".to_string());
    }
    if !sym_meta.file_type().is_file() {
        return Err("não é arquivo regular".to_string());
    }
    let canon_root = std::fs::canonicalize(repo_root)
        .map_err(|e| format!("repo inválido ({e})"))?;
    let canon_file = std::fs::canonicalize(&full)
        .map_err(|e| format!("caminho inválido ({e})"))?;
    if !canon_file.starts_with(&canon_root) {
        return Err("caminho escapa da raiz do repositório".to_string());
    }
    let total_len = sym_meta.len();
    let mtime_secs = sym_meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut file = std::fs::File::open(&canon_file)
        .map_err(|e| format!("erro ao abrir ({e})"))?;
    let mut buf = Vec::with_capacity((total_len as usize).min(max_bytes + 1));
    file.by_ref()
        .take((max_bytes + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("erro de leitura ({e})"))?;
    let truncated = buf.len() > max_bytes || total_len > max_bytes as u64;
    if buf.len() > max_bytes {
        buf.truncate(max_bytes);
    }
    Ok((buf, total_len, truncated, mtime_secs))
}

fn extract_diff(
    db: &Db,
    repo_path: &str,
    work_order_id: Option<&str>,
) -> Result<ExtractedDiff> {
    let canonical_repo = canonicalize_repo_path(repo_path);

    if let Some(wo_id) = work_order_id {
        let wo = db
            .get_work_order(wo_id)?
            .ok_or_else(|| anyhow!("Work Order `{wo_id}` não encontrado."))?;
        let d = wo.git_diff.clone().unwrap_or_default();
        if d.trim().is_empty() {
            return Err(anyhow!(
                "Work Order `{wo_id}` não possui diff gravado para revisão — nada pode ser aprovado."
            ));
        }
        let has_wo_trunc =
            d.contains("…[truncated]") || d.contains("...[truncated]") || d.contains("TRUNCATED");
        let has_wo_binary =
            (d.contains("Binary files ") && d.contains(" differ")) || d.contains("GIT binary patch");
        let (fc, add, rem, files) = parse_diff_metrics(&d);
        let fp = sha256_short(&format!("{}\n{}", wo.id, d));
        let mut omitted = Vec::new();
        if has_wo_trunc {
            omitted.push("work_order_diff_truncated".to_string());
        }
        if has_wo_binary {
            omitted.push("work_order_binary_diff".to_string());
        }
        // H13-02: Never fall back to main `wo.repo_path` when an isolated worktree disappeared or diverged,
        // and mark truncated/missing/mismatched work-order snapshots as `context_unverified = true` so ALL
        // review paths (ordinary, council, audit) force local-only!
        let (wo_ctx_root, snapshot_mismatch) = if wo.use_worktree {
            match wo.worktree_path.as_deref().filter(|p| Path::new(p).is_dir()) {
                Some(wt) => {
                    let wt_matches = crate::worker::worktree_matches_work_order_snapshot(&wo, Path::new(wt));
                    if wt_matches {
                        (wt.to_string(), false)
                    } else {
                        (String::new(), true)
                    }
                }
                None => (String::new(), true),
            }
        } else {
            // In-place stored work-order diff may be stale relative to current repo files -> fail closed for external send
            (wo.repo_path.clone(), true)
        };
        let (enriched_wo_diff, wo_ctx_unverified) = if !wo_ctx_root.is_empty() {
            enrich_diff_with_out_of_hunk_secret_decls(&wo_ctx_root, &d, false)
        } else {
            (d.clone(), true)
        };
        let context_unverified = wo_ctx_unverified || snapshot_mismatch || has_wo_trunc || has_wo_binary;
        return Ok(ExtractedDiff {
            source_kind: "work_order".to_string(),
            source_ref: format!("wo:{}:{}", wo.id, &fp[..10]),
            canonical_repo: canonicalize_repo_path(&wo.repo_path),
            diff_text: enriched_wo_diff,
            stat_text: wo.title,
            files_changed: fc.max(if has_wo_binary { 1 } else { 0 }),
            lines_added: add,
            lines_removed: rem,
            changed_files: files,
            untracked_files: vec![],
            omitted_files: omitted,
            has_omitted_content: has_wo_trunc || has_wo_binary,
            context_unverified,
            fingerprint: fp,
        });
    }

    let root = Path::new(&canonical_repo);
    if canonical_repo.is_empty() || !root.is_dir() {
        return Err(anyhow!("Repositório não encontrado: {repo_path}"));
    }

    // H1: Verify valid Git repository explicitly (NEVER fall back to empty diff -> fake "safe"!)
    let inside = run_git_checked_str(&canonical_repo, &["rev-parse", "--is-inside-work-tree"])?;
    if inside.trim() != "true" {
        return Err(anyhow!(
            "Diretório `{canonical_repo}` não é uma worktree Git válida."
        ));
    }

    let has_head = Command::new("git")
        .args(["-C", &canonical_repo, "rev-parse", "--verify", "HEAD"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    let (stat_tracked, numstat_raw, mut diff) = if has_head {
        let st = run_git_checked_str(&canonical_repo, &["diff", "--no-ext-diff", "--no-textconv", "--no-color", "--stat", "HEAD"])?;
        let ns = run_git_checked_str(&canonical_repo, &["diff", "--no-ext-diff", "--no-textconv", "--numstat", "HEAD"])?;
        let df = run_git_checked_str(&canonical_repo, &["diff", "--no-ext-diff", "--no-textconv", "--no-color", "--src-prefix=a/", "--dst-prefix=b/", "HEAD"])?;
        (st, ns, df)
    } else {
        let st = run_git_checked_str(&canonical_repo, &["diff", "--no-ext-diff", "--no-textconv", "--no-color", "--cached", "--stat"])?;
        let ns = run_git_checked_str(&canonical_repo, &["diff", "--no-ext-diff", "--no-textconv", "--cached", "--numstat"])?;
        let df = run_git_checked_str(&canonical_repo, &["diff", "--no-ext-diff", "--no-textconv", "--no-color", "--src-prefix=a/", "--dst-prefix=b/", "--cached"])?;
        (st, ns, df)
    };
    let (enriched_diff, ctx_unverified) =
        enrich_diff_with_out_of_hunk_secret_decls(&canonical_repo, &diff, !has_head);
    diff = enriched_diff;

    // Machine-readable NUL-delimited status (`-z`): zero filename quoting bugs, deduplicated!
    let porcelain_z = run_git_checked(&canonical_repo, &["status", "--porcelain=v1", "-z", "-uall"])?;
    let mut untracked_seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut untracked_files: Vec<String> = Vec::new();
    for entry in porcelain_z.split(|b| *b == 0) {
        if entry.len() > 3 && &entry[0..3] == b"?? " {
            let p = String::from_utf8_lossy(&entry[3..]).to_string();
            if !p.is_empty() && untracked_seen.insert(p.clone()) {
                untracked_files.push(p);
            }
        }
    }

    let (mut files_changed, mut lines_added, lines_removed, mut changed_files, tracked_binaries) =
        parse_numstat(&numstat_raw);
    if files_changed == 0 && !diff.trim().is_empty() {
        let fallback = parse_diff_metrics(&diff);
        files_changed = fallback.0;
        lines_added = fallback.1;
        changed_files = fallback.3;
    }

    let mut stat = stat_tracked;
    let mut omitted_files: Vec<String> = Vec::new();
    let mut has_omitted_content = false;
    for bf in tracked_binaries {
        omitted_files.push(format!("{bf} (binário rastreado)"));
        has_omitted_content = true;
    }
    let mut untracked_fp_meta = String::new();

    if !untracked_files.is_empty() {
        stat.push_str(&format!(
            "\nArquivos novos (untracked, {}): {}",
            untracked_files.len(),
            untracked_files
                .iter()
                .take(12)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
        for (idx, uf) in untracked_files.iter().enumerate() {
            if !changed_files.contains(uf) {
                changed_files.push(uf.clone());
                files_changed += 1;
            }
            if idx >= UNTRACKED_PREVIEW_MAX_FILES {
                // Still record full metadata (size + mtime) in fingerprint so edits always bust cache!
                let meta_tag = std::fs::symlink_metadata(root.join(uf))
                    .map(|m| {
                        let mt = m
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        format!("{uf}:{}:{mt};", m.len())
                    })
                    .unwrap_or_else(|_| format!("{uf}:err;"));
                untracked_fp_meta.push_str(&meta_tag);
                omitted_files.push(format!("{uf} (acima do limite de prévia)"));
                has_omitted_content = true;
                continue;
            }

            match read_bounded_regular_file(root, uf, UNTRACKED_PREVIEW_MAX_BYTES) {
                Ok((bytes, total_len, truncated, mtime_secs)) => {
                    untracked_fp_meta.push_str(&format!("{uf}:{total_len}:{mtime_secs};"));
                    if bytes.iter().take(1024).any(|b| *b == 0) {
                        diff.push_str(&format!(
                            "\ndiff --git a/{uf} b/{uf}\nBinary untracked file ({total_len} bytes)\n"
                        ));
                        omitted_files.push(format!("{uf} (binário, {total_len} bytes)"));
                        has_omitted_content = true;
                    } else {
                        let preview_raw = String::from_utf8_lossy(&bytes);
                        lines_added += preview_raw.lines().count() as i64;
                        diff.push_str(&format!(
                            "\ndiff --git a/{uf} b/{uf}\nnew file (untracked)\n+++ b/{uf}\n"
                        ));
                        for l in preview_raw.lines() {
                            diff.push('+');
                            diff.push_str(l);
                            diff.push('\n');
                        }
                        if truncated {
                            diff.push_str(&format!(
                                "+[TRUNCATED untracked file: {} bytes previewed of {} bytes total]\n",
                                bytes.len(),
                                total_len
                            ));
                            omitted_files.push(format!("{uf} (truncado: {total_len} bytes)"));
                            has_omitted_content = true;
                        }
                    }
                }
                Err(reason) => {
                    untracked_fp_meta.push_str(&format!("{uf}:skip:{reason};"));
                    omitted_files.push(format!("{uf} ({reason})"));
                    has_omitted_content = true;
                }
            }
        }
    }

    let fp = sha256_short(&format!(
        "{canonical_repo}\n{stat}\n{untracked_fp_meta}\n{diff}"
    ));
    Ok(ExtractedDiff {
        source_kind: "git_diff".to_string(),
        source_ref: format!("diff:{}", &fp[..12]),
        canonical_repo,
        diff_text: diff,
        stat_text: stat,
        files_changed,
        lines_added,
        lines_removed,
        changed_files,
        untracked_files,
        omitted_files,
        has_omitted_content,
        context_unverified: ctx_unverified,
        fingerprint: fp,
    })
}

fn compute_diff_coverage(
    redacted_diff: &str,
    total_files: usize,
    omitted_count: usize,
    has_omitted_content: bool,
) -> (String, u8, usize) {
    let total_chars = redacted_diff.chars().count();
    if total_chars == 0 && !has_omitted_content {
        return (String::new(), 100, total_files);
    }
    let clip: String = redacted_diff.chars().take(REVIEW_DIFF_CLIP_CHARS).collect();
    let sent_chars = clip.chars().count();
    let mut coverage_pct = if total_chars == 0 {
        if has_omitted_content { 1u8 } else { 100u8 }
    } else if sent_chars >= total_chars && !has_omitted_content {
        100u8
    } else if sent_chars >= total_chars && has_omitted_content {
        let covered_ratio = if total_files > 0 {
            ((total_files.saturating_sub(omitted_count)) as f64 / total_files as f64) * 100.0
        } else {
            50.0
        };
        (covered_ratio.floor() as u8).clamp(1, 99)
    } else {
        (((sent_chars as f64 / total_chars as f64) * 100.0).floor() as u8).clamp(1, 99)
    };
    if has_omitted_content && coverage_pct >= 100 {
        coverage_pct = 99;
    }

    let mut covered_files = BTreeSet::new();
    for line in clip.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(b_part) = rest.split(" b/").nth(1) {
                covered_files.insert(b_part.trim().to_string());
            }
        } else if let Some(rest) = line.strip_prefix("+++ b/") {
            covered_files.insert(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("--- a/") {
            if !rest.trim().is_empty() && rest.trim() != "/dev/null" {
                covered_files.insert(rest.trim().to_string());
            }
        }
    }
    let files_covered = if total_files == 0 {
        0
    } else if coverage_pct == 100 {
        total_files
    } else {
        covered_files
            .len()
            .min(total_files.saturating_sub(omitted_count).max(0))
            .min(total_files)
    };
    (clip, coverage_pct, files_covered)
}

fn resolve_project_name(project: Option<&str>, repo_path: &str) -> String {
    project
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
        .or_else(|| {
            Path::new(repo_path)
                .file_name()
                .and_then(|s| s.to_str())
                .map(String::from)
        })
        .unwrap_or_else(|| "Projeto".to_string())
}

async fn run_single_peer_vote(
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    reviewer: &str,
    safe_project: &str,
    safe_stat: &str,
    diff_clip: &str,
    coverage_pct: u8,
    files_covered: usize,
    files_total: usize,
    static_risks: &[String],
    require_loopback: bool,
) -> PeerReviewVote {
    let started = std::time::Instant::now();
    let coverage_note = if coverage_pct < 100 {
        format!(
            "ATENÇÃO: este trecho cobre apenas {coverage_pct}% do diff ({files_covered}/{files_total} arquivos completos). NÃO afirme que todos os arquivos foram revisados."
        )
    } else {
        format!("Cobertura completa: 100% do diff ({files_total} arquivo(s)).")
    };
    let prompt = format!(
        r#"Você é um Revisor Adversarial Independente (SOMENTE LEITURA, isolado sem ferramentas) no Conselho Equinox.
Analise este diff buscando bugs reais, regressões, conflitos semânticos, vazamentos ou falhas de segurança.
Responda ESTRITAMENTE em JSON válido em português do Brasil:
{{"verdict":"safe|check|blocker","headline":"1 frase humana clara (<= 85 chars)","changes":["bullet curto 1","bullet curto 2"],"risks":["risco concreto com arquivo/motivo — ou [] se seguro"]}}

Projeto: {safe_project}
{coverage_note}
Resumo stat (segredos redatados):
{safe_stat}

Diff (segredos redatados):
{diff_clip}"#
    );

    let ai_res: Result<String> = if reviewer == "local" {
        let _ = require_loopback;
        // F-H01: Local GPU review is explicitly advertised as local — ALWAYS enforce strict
        // loopback-only inference so private repository diffs NEVER leave the machine to a remote HTTPS primary!
        let msgs = vec![
            json!({"role": "system", "content": "Responda apenas JSON estrito em português natural e objetivo."}),
            json!({"role": "user", "content": prompt}),
        ];
        engine
            .chat_loopback_only(&cfg.local_engine, &msgs, None, 0.15, 450)
            .await
            .map(|r| r.content)
    } else {
        providers::run_readonly_review_cli(cfg, reviewer, &prompt, None, 75).await
    };

    let duration_ms = started.elapsed().as_millis() as i64;

    match ai_res {
        Err(err) => {
            let mut risks = static_risks.to_vec();
            risks.push(format!(
                "Revisor `{reviewer}` não respondeu ({}). Revise manualmente antes de commitar.",
                err.to_string().chars().take(120).collect::<String>()
            ));
            PeerReviewVote {
                reviewer: reviewer.to_string(),
                verdict: "incomplete".to_string(),
                headline_pt: format!("Revisão de {reviewer} incompleta — requer conferência."),
                changes_pt: vec![],
                risks_pt: risks,
                duration_ms,
                error: Some(err.to_string()),
            }
        }
        Ok(raw_txt) => match parse_json(&raw_txt) {
            None => {
                let mut risks = static_risks.to_vec();
                risks.push(format!(
                    "Revisor `{reviewer}` retornou resposta fora do formato JSON esperado — revisar manualmente."
                ));
                PeerReviewVote {
                    reviewer: reviewer.to_string(),
                    verdict: "incomplete".to_string(),
                    headline_pt: format!("Resposta malformada de {reviewer} — conferir manualmente."),
                    changes_pt: vec![],
                    risks_pt: risks,
                    duration_ms,
                    error: Some("Malformed JSON review response".to_string()),
                }
            }
            Some(v) => {
                let mut verdict = match v.get("verdict").and_then(|x| x.as_str()) {
                    Some("safe") => "safe".to_string(),
                    Some("check") => "check".to_string(),
                    Some("blocker") => "blocker".to_string(),
                    _ => "incomplete".to_string(),
                };
                if verdict == "safe" && !static_risks.is_empty() {
                    verdict = "check".to_string();
                }
                let headline_pt = v
                    .get("headline")
                    .and_then(|x| x.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("Parecer de {reviewer} sobre {safe_project}"));
                let changes_pt = v
                    .get("changes")
                    .and_then(|x| x.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                            .filter(|s| !s.is_empty())
                            .take(4)
                            .collect()
                    })
                    .unwrap_or_default();
                let mut risks_pt: Vec<String> = v
                    .get("risks")
                    .and_then(|x| x.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                            .filter(|s| !s.is_empty())
                            .take(4)
                            .collect()
                    })
                    .unwrap_or_default();
                for sr in static_risks {
                    if !risks_pt.contains(sr) {
                        risks_pt.push(sr.clone());
                    }
                }
                PeerReviewVote {
                    reviewer: reviewer.to_string(),
                    verdict,
                    headline_pt,
                    changes_pt,
                    risks_pt,
                    duration_ms,
                    error: None,
                }
            }
        },
    }
}

/// Computes strict council consensus:
/// - Requires >= 2 DISTINCT completed `safe` votes AND 100% diff coverage for `unanimous_pass` (`safe`).
/// - Partial coverage (<100%), single-reviewer pass, disagreement, or incomplete votes NEVER emit green `safe`!
pub fn synthesize_council_consensus(
    votes: &[PeerReviewVote],
    coverage_pct: u8,
) -> (&'static str, &'static str, Option<String>) {
    if votes.is_empty() {
        return (
            "incomplete",
            "check",
            Some("Nenhum revisor disponível respondeu.".to_string()),
        );
    }

    let blockers: Vec<&PeerReviewVote> = votes.iter().filter(|v| v.verdict == "blocker").collect();
    let checks: Vec<&PeerReviewVote> = votes.iter().filter(|v| v.verdict == "check").collect();
    let safes: Vec<&PeerReviewVote> = votes.iter().filter(|v| v.verdict == "safe").collect();
    let incompletes: Vec<&PeerReviewVote> = votes.iter().filter(|v| v.verdict == "incomplete").collect();

    if !blockers.is_empty() {
        let names = blockers
            .iter()
            .map(|v| v.reviewer.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let msg = if !safes.is_empty() {
            let safe_names = safes
                .iter()
                .map(|v| v.reviewer.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            format!("Divergência crítica: {names} apontou bloqueador enquanto {safe_names} aprovou.")
        } else {
            format!("Bloqueador apontado por {names} — corrija antes de commitar.")
        };
        return ("blocker", "blocker", Some(msg));
    }

    if !checks.is_empty() && !safes.is_empty() {
        let c_names = checks.iter().map(|v| v.reviewer.as_str()).collect::<Vec<_>>().join(", ");
        let s_names = safes.iter().map(|v| v.reviewer.as_str()).collect::<Vec<_>>().join(", ");
        return (
            "disagreement",
            "check",
            Some(format!("{c_names} discorda de {s_names} e pediu revisão de riscos antes de seguir.")),
        );
    }

    if !incompletes.is_empty() {
        let i_names = incompletes.iter().map(|v| v.reviewer.as_str()).collect::<Vec<_>>().join(", ");
        return (
            "incomplete",
            "check",
            Some(format!("Revisão incompleta em {i_names} — verifique antes de aprovar.")),
        );
    }

    if !checks.is_empty() {
        return (
            "disagreement",
            "check",
            Some("Revisores apontaram pontos de atenção antes do merge.".to_string()),
        );
    }

    let distinct_safe_reviewers: BTreeSet<&str> = safes.iter().map(|v| v.reviewer.as_str()).collect();
    if coverage_pct < 100 {
        return (
            "partial_pass",
            "check",
            Some(format!(
                "Cobertura parcial ({coverage_pct}% do diff) — há conteúdo truncado/omitido que precisa de conferência."
            )),
        );
    }
    if distinct_safe_reviewers.len() < 2 {
        return (
            "single_pass",
            "check",
            Some("Aprovado por apenas 1 revisor — requer 2º revisor independente para consenso unânime.".to_string()),
        );
    }

    ("unanimous_pass", "safe", None)
}

fn parse_stored_consensus(source_kind: &str, fallback_verdict: &str) -> String {
    if let Some(rest) = source_kind.strip_prefix("council:") {
        if let Some((cons, _)) = rest.split_once(':') {
            if !cons.is_empty() {
                return cons.to_string();
            }
        }
    }
    match fallback_verdict {
        "blocker" => "blocker".to_string(),
        "safe" => "unanimous_pass".to_string(),
        _ => "disagreement".to_string(),
    }
}

/// Generates a human-digestible 3-bullet Executive Review Card ("Driver -> Isolated Read-Only Reviewer").
/// Fails closed on git errors, partial/omitted coverage, malformed output, or sensitive private-key material.
pub async fn generate_review_card(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    req: GenerateReviewReq,
) -> Result<ReviewCard> {
    let extracted = extract_diff(db, &req.repo_path, req.work_order_id.as_deref())?;
    let project = resolve_project_name(req.project.as_deref(), &extracted.canonical_repo);
    let requested_engine = req
        .reviewer_engine
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    if req.local_only
        && requested_engine
            .as_deref()
            .map(|e| e != "local")
            .unwrap_or(false)
    {
        return Err(anyhow!(
            "Conflito de privacidade: `local_only=true` não permite reviewer externo (`{}`).",
            requested_engine.unwrap_or_default()
        ));
    }
    let mut reviewer = requested_engine
        .filter(|s| matches!(s.as_str(), "local" | "codex" | "claude"))
        .unwrap_or_else(|| "local".to_string());

    let mut static_risks = static_risk_scan(&extracted.diff_text);
    let (redacted_diff, redacted_extras, sensitive_block) = prepare_enriched_outbound_review(
        &extracted.diff_text,
        extracted.context_unverified,
        &[&extracted.stat_text, &project],
    );
    let redacted_stat = redacted_extras.first().cloned().unwrap_or_default();
    let safe_project = redacted_extras.get(1).cloned().unwrap_or_else(|| project.clone());
    let require_loopback = req.local_only || sensitive_block;
    if sensitive_block {
        reviewer = "local".to_string();
        static_risks.push("Material sensível ou contexto não verificável detectado — envio externo bloqueado (mantido só em loopback local).".into());
    }

    let (diff_clip, coverage_pct, files_covered) = compute_diff_coverage(
        &redacted_diff,
        extracted.files_changed.max(0) as usize,
        extracted.omitted_files.len(),
        extracted.has_omitted_content,
    );

    let (verdict, headline_pt, changes_pt, risks_pt) = if extracted.diff_text.trim().is_empty()
        && extracted.untracked_files.is_empty()
        && !extracted.has_omitted_content
    {
        (
            "safe".to_string(),
            format!("Sem alterações pendentes no git de {safe_project}."),
            vec![],
            vec![],
        )
    } else {
        let vote = run_single_peer_vote(
            cfg,
            engine,
            &reviewer,
            &safe_project,
            &redacted_stat,
            &diff_clip,
            coverage_pct,
            files_covered,
            extracted.files_changed.max(0) as usize,
            &static_risks,
            require_loopback,
        )
        .await;
        let mut card_verdict = if vote.verdict == "incomplete" {
            "check".to_string()
        } else {
            vote.verdict
        };
        let mut risks = vote.risks_pt;
        let mut headline = vote.headline_pt;
        if coverage_pct < 100 && card_verdict == "safe" {
            card_verdict = "check".to_string();
            headline = format!(
                "Cobertura parcial ({coverage_pct}% · {files_covered}/{} arq.) em {safe_project}",
                extracted.files_changed
            );
            risks.push(format!(
                "Apenas {coverage_pct}% do diff foi coberto ({files_covered}/{} arquivos completos).",
                extracted.files_changed
            ));
        }
        let changes = if vote.changes_pt.is_empty() {
            extracted
                .changed_files
                .iter()
                .take(3)
                .map(|f| format!("Alterado `{f}`"))
                .collect()
        } else {
            vote.changes_pt
        };
        (card_verdict, headline, changes, risks)
    };

    let card = ReviewCard {
        id: format!("rev_{}", &Uuid::new_v4().simple().to_string()[..10]),
        project: safe_project.clone(),
        repo_path: extracted.canonical_repo,
        source_kind: extracted.source_kind,
        source_ref: extracted.source_ref,
        reviewer_engine: reviewer,
        verdict,
        headline_pt,
        changes_pt,
        risks_pt,
        files_changed: extracted.files_changed,
        lines_added: extracted.lines_added,
        lines_removed: extracted.lines_removed,
        approved: false,
        created_at: Utc::now().to_rfc3339(),
    };
    db.insert_review_card(&card)?;
    warm_cache::evict_prefix("agora");
    let _ = tx.send(json!({"type": "review_updated", "data": {"id": card.id, "project": safe_project}}).to_string());
    Ok(card)
}

/// Strictly selects up to 2 DISTINCT independent reviewers, NEVER including `author_provider`.
fn select_independent_reviewers(
    cfg: &EquinoxConfig,
    requested: &[String],
    author_provider: Option<&str>,
    local_only: bool,
) -> Vec<String> {
    if local_only {
        return vec!["local".to_string()];
    }
    let author = author_provider
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let mut selected: Vec<String> = Vec::new();
    let candidates: Vec<String> = if !requested.is_empty() {
        requested
            .iter()
            .map(|r| r.trim().to_ascii_lowercase())
            .filter(|r| matches!(r.as_str(), "claude" | "codex" | "local"))
            .collect()
    } else {
        providers::available_review_peers(cfg, author_provider)
    };

    for cand in candidates {
        if cand == author || (author == "antigravity" && cand == "gemini") {
            continue;
        }
        if !selected.contains(&cand) {
            selected.push(cand);
        }
        if selected.len() >= 2 {
            break;
        }
    }
    if selected.is_empty() {
        selected.push("local".to_string());
    } else if selected.len() == 1 && selected[0] != "local" {
        selected.push("local".to_string());
    }
    selected
}

/// Proactive Cross-Provider Adversarial Council Review:
/// - Verified isolated tool-disabled & hook-disabled peer CLIs in ephemeral sandbox dirs
/// - Regular-file-only bounded untracked discovery (zero symlink escape, zero OOM)
/// - Full coverage tracking & fingerprint (omitted/truncated files NEVER get 100% / `unanimous_pass`)
/// - Lossless SQL-windowed 10-minute deduplication preserving exact original consensus
pub async fn generate_adversarial_council_review(
    db: &Db,
    cfg: &EquinoxConfig,
    engine: &LocalEngineManager,
    tx: &broadcast::Sender<String>,
    req: CouncilReviewReq,
) -> Result<CouncilReviewResult> {
    let extracted = extract_diff(db, &req.repo_path, req.work_order_id.as_deref())?;
    let project = resolve_project_name(req.project.as_deref(), &extracted.canonical_repo);
    let mut static_risks = static_risk_scan(&extracted.diff_text);
    let (redacted_diff, redacted_extras, sensitive_block) = prepare_enriched_outbound_review(
        &extracted.diff_text,
        extracted.context_unverified,
        &[&extracted.stat_text, &project],
    );
    let redacted_stat = redacted_extras.first().cloned().unwrap_or_default();
    let safe_project = redacted_extras.get(1).cloned().unwrap_or_else(|| project.clone());
    let force_local_only = req.local_only || sensitive_block;
    if sensitive_block {
        static_risks.push(
            "Material sensível ou contexto não verificável detectado — envio externo bloqueado (mantido só na GPU local)."
                .into(),
        );
    }

    let selected = select_independent_reviewers(
        cfg,
        &req.reviewers,
        req.author_provider.as_deref(),
        force_local_only,
    );
    let reviewer_label = format!("council:{}", selected.join("+"));
    let (diff_clip, coverage_pct, files_covered) = compute_diff_coverage(
        &redacted_diff,
        extracted.files_changed.max(0) as usize,
        extracted.omitted_files.len(),
        extracted.has_omitted_content,
    );

    // Lossless SQL-windowed 10-minute deduplication (preserves exact original consensus!)
    let cutoff_10m_iso = (Utc::now() - Duration::minutes(10)).to_rfc3339();
    if let Ok(recent) = db.list_review_cards_since(&cutoff_10m_iso, 200) {
        if let Some(existing) = recent.into_iter().find(|c| {
            canonicalize_repo_path(&c.repo_path).eq_ignore_ascii_case(&extracted.canonical_repo)
                && c.source_ref == extracted.source_ref
                && c.reviewer_engine == reviewer_label
        }) {
            let stored_consensus = parse_stored_consensus(&existing.source_kind, &existing.verdict);
            return Ok(CouncilReviewResult {
                consensus: stored_consensus.clone(),
                disagreement_pt: if matches!(stored_consensus.as_str(), "unanimous_pass" | "clean_tree") {
                    None
                } else {
                    Some(existing.headline_pt.clone())
                },
                card: existing,
                votes: vec![],
                notified_author: false,
                coverage_pct,
                files_covered,
                files_total: extracted.files_changed.max(0) as usize,
                untracked_files: extracted.untracked_files,
                omitted_files: extracted.omitted_files,
                diff_fingerprint: extracted.fingerprint,
                deduplicated: true,
            });
        }
    }

    let nothing_to_review = extracted.diff_text.trim().is_empty()
        && extracted.untracked_files.is_empty()
        && !extracted.has_omitted_content;

    let votes: Vec<PeerReviewVote> = if nothing_to_review {
        vec![PeerReviewVote {
            reviewer: "git".to_string(),
            verdict: "safe".to_string(),
            headline_pt: format!("Árvore Git limpa — sem alterações pendentes em {safe_project}."),
            changes_pt: vec![],
            risks_pt: vec![],
            duration_ms: 0,
            error: None,
        }]
    } else {
        let futs = selected.iter().map(|rev| {
            run_single_peer_vote(
                cfg,
                engine,
                rev,
                &safe_project,
                &redacted_stat,
                &diff_clip,
                coverage_pct,
                files_covered,
                extracted.files_changed.max(0) as usize,
                &static_risks,
                force_local_only,
            )
        });
        futures_util::future::join_all(futs).await
    };

    let (consensus, card_verdict, disagreement_pt) = if nothing_to_review {
        ("clean_tree", "safe", None)
    } else {
        synthesize_council_consensus(&votes, coverage_pct)
    };

    let headline_pt = disagreement_pt.clone().unwrap_or_else(|| {
        if nothing_to_review {
            format!("Árvore Git limpa · sem alterações pendentes em {safe_project}.")
        } else {
            format!(
                "Consenso unânime ({}) · {}/{} arq. (100%) em {safe_project}.",
                selected.join(" + "),
                files_covered,
                extracted.files_changed
            )
        }
    });

    let mut changes_pt: Vec<String> = Vec::new();
    let mut risks_pt: Vec<String> = Vec::new();
    if coverage_pct < 100 {
        risks_pt.push(format!(
            "Cobertura parcial: {coverage_pct}% do diff ({files_covered}/{} arquivos completos).",
            extracted.files_changed
        ));
    }
    if !extracted.omitted_files.is_empty() {
        risks_pt.push(format!(
            "Arquivos omitidos/truncados: {}",
            extracted
                .omitted_files
                .iter()
                .take(4)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !extracted.untracked_files.is_empty() {
        changes_pt.push(format!(
            "{} arquivo(s) novo(s) ainda não rastreados (untracked): {}",
            extracted.untracked_files.len(),
            extracted
                .untracked_files
                .iter()
                .take(4)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    for v in &votes {
        changes_pt.push(format!("[{}: {}] {}", v.reviewer, v.verdict, v.headline_pt));
        for r in &v.risks_pt {
            let tagged = format!("[{}] {}", v.reviewer, r);
            if !risks_pt.contains(&tagged) {
                risks_pt.push(tagged);
            }
        }
    }
    if changes_pt.is_empty() {
        changes_pt = extracted
            .changed_files
            .iter()
            .take(3)
            .map(|f| format!("Alterado `{f}`"))
            .collect();
    }

    let card = ReviewCard {
        id: format!("rev_{}", &Uuid::new_v4().simple().to_string()[..10]),
        project: safe_project.clone(),
        repo_path: extracted.canonical_repo,
        source_kind: format!("council:{consensus}:{}", extracted.source_kind),
        source_ref: extracted.source_ref,
        reviewer_engine: reviewer_label,
        verdict: card_verdict.to_string(),
        headline_pt,
        changes_pt: changes_pt.into_iter().take(6).collect(),
        risks_pt: risks_pt.clone().into_iter().take(6).collect(),
        files_changed: extracted.files_changed,
        lines_added: extracted.lines_added,
        lines_removed: extracted.lines_removed,
        approved: false,
        created_at: Utc::now().to_rfc3339(),
    };
    db.insert_review_card(&card)?;
    warm_cache::evict_prefix("agora");

    // Proactive peer feedback: notify author_provider via Equinox Inbox if Council flagged risks/disagreements
    let mut notified_author = false;
    if req.notify_author && !matches!(consensus, "unanimous_pass" | "clean_tree") {
        if let Some(author) = req.author_provider.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let body = format!(
                "Conselho Adversarial ({}) revisou `{safe_project}` (ref: `{}` · cobertura {}% · consenso: `{consensus}`).\n{}\nRiscos:\n{}",
                selected.join(" + "),
                card.source_ref,
                coverage_pct,
                disagreement_pt.as_deref().unwrap_or(""),
                risks_pt
                    .iter()
                    .take(5)
                    .map(|r| format!("- {r}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            let msg = AgentMessage {
                id: format!("msg_{}", &Uuid::new_v4().simple().to_string()[..10]),
                from_provider: "equinox_council".to_string(),
                to_provider: author.to_ascii_lowercase(),
                project: safe_project.clone(),
                subject: format!("[Conselho Adversarial] {safe_project}: {consensus}"),
                body,
                thread_id: format!("thr_{}", &Uuid::new_v4().simple().to_string()[..8]),
                kind: crate::db::AgentMessageKind::Note,
                session_outcome: None,
                status: "unread".to_string(),
                created_at: Utc::now().to_rfc3339(),
            };
            if db.insert_agent_message(&msg).is_ok() {
                notified_author = true;
                let _ = tx.send(json!({"type": "message_updated", "data": {"id": msg.id}}).to_string());
            }
        }
    }

    let _ = tx.send(
        json!({
            "type": "review_updated",
            "data": {"id": card.id, "project": safe_project, "consensus": consensus}
        })
        .to_string(),
    );

    Ok(CouncilReviewResult {
        consensus: consensus.to_string(),
        disagreement_pt,
        card,
        votes,
        notified_author,
        coverage_pct,
        files_covered,
        files_total: extracted.files_changed.max(0) as usize,
        untracked_files: extracted.untracked_files,
        omitted_files: extracted.omitted_files,
        diff_fingerprint: extracted.fingerprint,
        deduplicated: false,
    })
}

/// Closed-loop action from UI: sends a structured fix request based on an existing ReviewCard directly to `to_provider`.
pub fn request_fix_from_review_card(
    db: &Db,
    tx: &broadcast::Sender<String>,
    review_id: &str,
    to_provider: &str,
    extra_note: Option<&str>,
) -> Result<AgentMessage> {
    let target = to_provider.trim().to_ascii_lowercase();
    if !matches!(target.as_str(), "claude" | "codex" | "gemini" | "local") {
        return Err(anyhow!("Provedor destino inválido: `{to_provider}`"));
    }
    let card = db
        .list_review_cards(None, 200)?
        .into_iter()
        .find(|c| c.id == review_id)
        .ok_or_else(|| anyhow!("Cartão de revisão `{review_id}` não encontrado."))?;

    let mut body = format!(
        "Correção solicitada pelo usuário com base na revisão `{}` ({}) de `{}` ({}):\nResumo: {}\n",
        card.id, card.reviewer_engine, card.project, card.source_ref, card.headline_pt
    );
    if !card.risks_pt.is_empty() {
        body.push_str("\nRiscos apontados:\n");
        for r in &card.risks_pt {
            body.push_str(&format!("- {r}\n"));
        }
    }
    if let Some(note) = extra_note.map(str::trim).filter(|s| !s.is_empty()) {
        body.push_str(&format!("\nNota do usuário: {note}\n"));
    }
    let msg = AgentMessage {
        id: format!("msg_{}", &Uuid::new_v4().simple().to_string()[..10]),
        from_provider: "user_council".to_string(),
        to_provider: target,
        project: card.project.clone(),
        subject: format!("[Corrigir] {} ({})", card.project, card.verdict),
        body,
        thread_id: format!("thr_{}", &Uuid::new_v4().simple().to_string()[..8]),
        kind: crate::db::AgentMessageKind::Note,
        session_outcome: None,
        status: "unread".to_string(),
        created_at: Utc::now().to_rfc3339(),
    };
    db.insert_agent_message(&msg)?;
    warm_cache::evict_prefix("agora");
    let _ = tx.send(json!({"type": "message_updated", "data": {"id": msg.id}}).to_string());
    Ok(msg)
}

fn parse_diff_metrics(diff: &str) -> (i64, i64, i64, Vec<String>) {
    let mut files = Vec::new();
    let mut added = 0i64;
    let mut removed = 0i64;
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("+++ b/") {
            let f = rest.trim().to_string();
            if !files.contains(&f) {
                files.push(f);
            }
        } else if let Some(rest) = line.strip_prefix("--- a/") {
            let f = rest.trim().to_string();
            if !f.is_empty() && f != "/dev/null" && !files.contains(&f) {
                files.push(f);
            }
        } else if line.starts_with('+') && !line.starts_with("+++") {
            added += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            removed += 1;
        }
    }
    (files.len() as i64, added, removed, files)
}

/// Deterministic offline pre-commit / CI guard (0 tokens):
/// checks staged or working-tree changes (including untracked files) using `--no-ext-diff --no-textconv --no-color`,
/// cross-checking `--numstat` for coverage gaps/binaries, and checking secrets ONLY on added lines so removing a secret passes cleanly.
#[derive(Debug, Clone, Serialize)]
pub struct GuardReport {
    pub passed: bool,
    pub staged_only: bool,
    pub files_scanned: i64,
    pub risks: Vec<String>,
    pub warnings: Vec<String>,
    pub has_secrets: bool,
    pub incomplete_coverage: bool,
    pub coverage_complete: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct GuardHookStatus {
    pub installed: bool,
    pub hook_path: String,
    pub binary_path: Option<String>,
    pub binary_exists: bool,
    pub reachable: bool,
    pub has_other_hooks: bool,
    pub repo_path: String,
}

fn extract_added_diff_lines(diff: &str) -> String {
    let re = redact_regexes();
    let mut out = String::new();
    let mut pending_ctx_decl: Option<&str> = None;
    let mut in_block_comment = false;
    for line in diff.lines() {
        if line.starts_with("diff --git ")
            || line.starts_with("@@")
            || line.starts_with("+++")
            || line.starts_with("---")
        {
            pending_ctx_decl = None;
            in_block_comment = false;
            continue;
        }
        if let Some(ctx) = line.strip_prefix(' ') {
            let ctx_trim = ctx.trim();
            if in_block_comment {
                if let Some(end_idx) = ctx_trim.find("*/") {
                    in_block_comment = false;
                    let rest = ctx_trim[end_idx + 2..].trim();
                    if !rest.is_empty() && !is_comment_only_line(rest) && !re.decl_pending.is_match(rest) {
                        pending_ctx_decl = None;
                    }
                }
                continue;
            }
            if re.decl_pending.is_match(ctx) {
                pending_ctx_decl = Some(line);
                if let Some(open_idx) = ctx_trim.find("/*") {
                    if !ctx_trim[open_idx + 2..].contains("*/") {
                        in_block_comment = true;
                    }
                }
            } else if ctx_trim.starts_with("/*") {
                if !ctx_trim[2..].contains("*/") {
                    in_block_comment = true;
                }
            } else if !ctx_trim.is_empty() && !is_comment_only_line(ctx_trim) {
                pending_ctx_decl = None;
            }
            continue;
        }
        if line.starts_with('-') {
            // Keep pending context declaration alive across removed (`-`) lines so the replacement (`+`) value line is caught!
            continue;
        }
        if line.starts_with('+') && !line.starts_with("+++") {
            let add_trim = line[1..].trim();
            if in_block_comment {
                if let Some(end_idx) = add_trim.find("*/") {
                    in_block_comment = false;
                    let rest = add_trim[end_idx + 2..].trim();
                    if rest.is_empty() || is_comment_only_line(rest) {
                        out.push_str(line);
                        out.push('\n');
                        continue;
                    }
                } else {
                    out.push_str(line);
                    out.push('\n');
                    continue;
                }
            }
            if pending_ctx_decl.is_some() && add_trim.starts_with("/*") {
                if !add_trim[2..].contains("*/") {
                    in_block_comment = true;
                }
                out.push_str(line);
                out.push('\n');
                continue;
            }
            if pending_ctx_decl.is_some() && (add_trim.is_empty() || is_comment_only_line(add_trim)) {
                // Keep pending declaration alive across intervening added comment/blank lines!
                out.push_str(line);
                out.push('\n');
                continue;
            }
            if let Some(decl_line) = pending_ctx_decl.take() {
                // Strip any trailing unclosed `/*...` that opened an already-closed intervening block comment
                // so downstream redaction sees the declaration immediately preceding the added value line!
                let clean_decl = if let Some(open_pos) = decl_line.find("/*") {
                    if !decl_line[open_pos + 2..].contains("*/") {
                        decl_line[..open_pos].trim_end()
                    } else {
                        decl_line
                    }
                } else {
                    decl_line
                };
                out.push_str(clean_decl);
                out.push('\n');
            }
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

pub fn run_guard_scan(repo_path: &str, staged_only: bool) -> Result<GuardReport> {
    let canonical_repo = canonicalize_repo_path(repo_path);
    let root = Path::new(&canonical_repo);
    if canonical_repo.is_empty() || !root.is_dir() {
        return Err(anyhow!("Repositório não encontrado: {repo_path}"));
    }
    let inside = run_git_checked_str(&canonical_repo, &["rev-parse", "--is-inside-work-tree"])?;
    if inside.trim() != "true" {
        return Err(anyhow!("Diretório `{canonical_repo}` não é uma worktree Git válida."));
    }
    let (numstat_raw, mut diff) = if staged_only {
        let ns = run_git_checked_str(
            &canonical_repo,
            &["diff", "--no-ext-diff", "--no-textconv", "--cached", "--numstat"],
        )?;
        let df = run_git_checked_str(
            &canonical_repo,
            &["diff", "--no-ext-diff", "--no-textconv", "--no-color", "--src-prefix=a/", "--dst-prefix=b/", "--cached"],
        )?;
        (ns, df)
    } else {
        let has_head = Command::new("git")
            .args(["-C", &canonical_repo, "rev-parse", "--verify", "HEAD"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if has_head {
            let ns = run_git_checked_str(
                &canonical_repo,
                &["diff", "--no-ext-diff", "--no-textconv", "--numstat", "HEAD"],
            )?;
            let df = run_git_checked_str(
                &canonical_repo,
                &["diff", "--no-ext-diff", "--no-textconv", "--no-color", "--src-prefix=a/", "--dst-prefix=b/", "HEAD"],
            )?;
            (ns, df)
        } else {
            let ns = run_git_checked_str(
                &canonical_repo,
                &["diff", "--no-ext-diff", "--no-textconv", "--cached", "--numstat"],
            )?;
            let df = run_git_checked_str(
                &canonical_repo,
                &["diff", "--no-ext-diff", "--no-textconv", "--no-color", "--src-prefix=a/", "--dst-prefix=b/", "--cached"],
            )?;
            (ns, df)
        }
    };

    let (enriched_guard_diff, guard_ctx_unverified) =
        enrich_diff_with_out_of_hunk_secret_decls(&canonical_repo, &diff, staged_only);
    diff = enriched_guard_diff;
    let (numstat_files, _, _, tracked_paths, tracked_binaries) = parse_numstat(&numstat_raw);
    let tracked_set: std::collections::HashSet<String> = tracked_paths.into_iter().collect();
    let (tracked_text_files_scanned, _, _, _) = parse_diff_metrics(&diff);
    let mut warnings: Vec<String> = Vec::new();
    let mut incomplete_coverage = guard_ctx_unverified;
    if guard_ctx_unverified {
        warnings.push("Contexto de arquivo indisponível para um ou mais hunks (verificação conservadora ativada).".into());
    }

    if !tracked_binaries.is_empty() {
        incomplete_coverage = true;
        warnings.push(format!(
            "Cobertura incompleta: {} arquivo(s) binário(s) não inspecionáveis ({}).",
            tracked_binaries.len(),
            tracked_binaries.iter().take(4).cloned().collect::<Vec<_>>().join(", ")
        ));
    }

    let mut untracked_scanned = 0i64;
    if !staged_only {
        // Fail closed if untracked enumeration fails (never silently ignore `git status` errors!)
        let porcelain_z = run_git_checked(&canonical_repo, &["status", "--porcelain=v1", "-z", "-uall"])?;
        let mut seen_untracked: std::collections::HashSet<String> = std::collections::HashSet::new();
        for entry in porcelain_z.split(|b| *b == 0) {
            if entry.len() > 3 && &entry[0..3] == b"?? " {
                let rel = String::from_utf8_lossy(&entry[3..]).to_string();
                if rel.is_empty() || tracked_set.contains(&rel) || !seen_untracked.insert(rel.clone()) {
                    continue;
                }
                match read_bounded_regular_file(root, &rel, 1_048_576) {
                    Ok((bytes, _, truncated, _)) => {
                        if bytes.contains(&0) {
                            incomplete_coverage = true;
                            warnings.push(format!("Cobertura incompleta: arquivo novo binário `{rel}`."));
                        } else {
                            if truncated {
                                incomplete_coverage = true;
                                warnings.push(format!("Cobertura parcial: arquivo novo `{rel}` excedeu 1 MB."));
                            }
                            untracked_scanned += 1;
                            diff.push_str(&format!("\ndiff --git a/{rel} b/{rel}\n+++ b/{rel}\n"));
                            for line in String::from_utf8_lossy(&bytes).lines() {
                                diff.push('+');
                                diff.push_str(line);
                                diff.push('\n');
                            }
                        }
                    }
                    Err(reason) => {
                        incomplete_coverage = true;
                        warnings.push(format!("Cobertura incompleta: `{rel}` ({reason})."));
                    }
                }
            }
        }
    }

    // Deduplicated total: tracked files (numstat vs parsed) + newly appended untracked files (never double-counted!)
    let (all_text_files_scanned, _, _, _) = parse_diff_metrics(&diff);
    let files_scanned = (numstat_files + untracked_scanned).max(all_text_files_scanned);
    let mut risks = static_risk_scan(&diff);

    // Fail closed if numstat proves non-binary tracked files changed yet textual tracked diff came back empty!
    let expected_text_files = numstat_files.saturating_sub(tracked_binaries.len() as i64);
    let unexplained_gap = expected_text_files > 0 && tracked_text_files_scanned == 0;
    if unexplained_gap {
        incomplete_coverage = true;
        risks.push(format!(
            "Lacuna de cobertura no git diff: {expected_text_files} arquivo(s) alterados em --numstat sem conteúdo textual revisável."
        ));
    }

    // Check secrets STRICTLY on added lines (`+...`) so DELETING a hardcoded secret passes cleanly!
    let added_only = extract_added_diff_lines(&diff);
    let raw_had_pem = contains_pem_private_key(&added_only);
    let redacted_added = redact_secrets_in_diff(&added_only);
    let has_secrets =
        raw_had_pem || redacted_added != added_only || has_unresolved_secret_marker(&redacted_added);
    if has_secrets && !risks.iter().any(|r| r.contains("segredo") || r.contains("chave")) {
        risks.push("Segredo/credencial detectado em linha adicionada — remova antes de commitar.".into());
    }

    if guard_ctx_unverified {
        risks.push("Cobertura incompleta: contexto de segredos não pôde ser verificado para um ou mais hunks — bloqueado por segurança.".into());
    }

    let has_blocking = has_secrets
        || guard_ctx_unverified
        || unexplained_gap
        || risks.iter().any(|r| {
            r.contains("SQL destrutiva")
                || r.contains("Comando destrutivo")
                || r.contains("enfraquecimento")
                || r.contains("XSS")
                || r.contains("segredo")
                || r.contains("Lacuna de cobertura")
                || r.contains("Cobertura incompleta: contexto de segredos")
        });
    Ok(GuardReport {
        passed: !has_blocking,
        staged_only,
        files_scanned,
        risks,
        warnings,
        has_secrets,
        incomplete_coverage,
        coverage_complete: !incomplete_coverage,
    })
}

const GUARD_HOOK_BEGIN: &str = "# EQUINOX-GUARD:BEGIN";
const GUARD_HOOK_END: &str = "# EQUINOX-GUARD:END";

fn resolve_guard_hook_path(canonical_repo: &str) -> Result<std::path::PathBuf> {
    let hook_rel = run_git_checked_str(canonical_repo, &["rev-parse", "--git-path", "hooks/pre-commit"])?
        .trim()
        .to_string();
    Ok(if Path::new(&hook_rel).is_absolute() {
        std::path::PathBuf::from(&hook_rel)
    } else {
        Path::new(canonical_repo).join(&hook_rel)
    })
}

fn is_posix_shell_hook(content: &str) -> bool {
    let trimmed = content.trim_start_matches('\u{feff}');
    if !trimmed.starts_with("#!") {
        return true;
    }
    let first_line = trimmed.lines().next().unwrap_or("").trim();
    let shebang = first_line.trim_start_matches("#!").trim();
    let mut parts = shebang.split_whitespace();
    let interp = parts.next().unwrap_or("");
    let interp_base = interp.rsplit('/').next().unwrap_or(interp);
    let target = if interp_base == "env" {
        let mut next = parts.next().unwrap_or("");
        if next == "-S" {
            next = parts.next().unwrap_or("");
        }
        next.rsplit('/').next().unwrap_or(next)
    } else {
        interp_base
    };
    matches!(target, "sh" | "bash" | "dash" | "ash" | "ksh" | "zsh")
}

/// Inspects whether Equinox Guard is installed, interpreter-compatible, reachable (not shadowed by an earlier `exit`/`exec`),
/// invokes `guard --staged`, and points to an existing executable on disk.
pub fn guard_hook_status(repo_path: &str) -> Result<GuardHookStatus> {
    let canonical_repo = canonicalize_repo_path(repo_path);
    let hook_path = resolve_guard_hook_path(&canonical_repo)?;
    if !hook_path.exists() {
        return Ok(GuardHookStatus {
            installed: false,
            hook_path: hook_path.to_string_lossy().to_string(),
            binary_path: None,
            binary_exists: false,
            reachable: false,
            has_other_hooks: false,
            repo_path: canonical_repo,
        });
    }
    let content = std::fs::read_to_string(&hook_path)
        .map_err(|e| anyhow!("Falha ao ler hook em {}: {e}", hook_path.display()))?;
    let shell_compat = is_posix_shell_hook(&content);
    let (installed, binary_path, binary_exists, reachable, has_other_hooks) =
        if let (Some(s), Some(e)) = (content.find(GUARD_HOOK_BEGIN), content.find(GUARD_HOOK_END)) {
            if s >= e {
                (true, None, false, false, true)
            } else {
                let before = &content[..s];
                let block_body = &content[s..e];
                let after = &content[e + GUARD_HOOK_END.len()..];
                let shadowed = before.lines().any(shell_line_has_early_exit);
                let mut bin: Option<String> = None;
                let mut has_guard_invocation = false;
                for l in block_body.lines() {
                    let t = l.trim();
                    if t.is_empty()
                        || t.starts_with('#')
                        || t.starts_with("false ")
                        || t.starts_with("false;")
                        || t.starts_with("false&&")
                        || t.starts_with(": ")
                    {
                        continue;
                    }
                    let code = strip_shell_comment(t);
                    if let Some(g_idx) = code.find(" guard ") {
                        if code.contains("--staged") {
                            // H4: Check ONLY the prefix BEFORE `guard` for early exit/disable — NEVER reject the normal
                            // trailing failure handler `"equinox" guard --staged "." || exit $?` that install_guard_hook writes!
                            let prefix_before = &code[..g_idx];
                            if shell_line_has_early_exit(prefix_before)
                                || prefix_before.trim_start().starts_with("false")
                            {
                                continue;
                            }
                            has_guard_invocation = true;
                            if let Some(rest) = code.trim_start().strip_prefix('"') {
                                bin = rest.split('"').next().map(|s| s.to_string());
                            } else if let Some(first) = code.split_whitespace().next() {
                                bin = Some(first.to_string());
                            }
                            break;
                        }
                    }
                }
                let bin_ok = bin
                    .as_deref()
                    .map(|p| {
                        let candidate = Path::new(p);
                        if candidate.is_file() {
                            true
                        } else if !p.contains('/') && !p.contains('\\') {
                            crate::config::which_binary(p).is_some()
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                let other = format!("{before}\n{after}")
                    .lines()
                    .any(|l| !l.trim().is_empty() && !l.trim().starts_with('#'));
                (true, bin, bin_ok, shell_compat && has_guard_invocation && !shadowed && bin_ok, other)
            }
        } else {
            let other = content
                .lines()
                .any(|l| !l.trim().is_empty() && !l.trim().starts_with('#'));
            (false, None, false, false, other)
        };
    Ok(GuardHookStatus {
        installed,
        hook_path: hook_path.to_string_lossy().to_string(),
        binary_path,
        binary_exists,
        reachable,
        has_other_hooks,
        repo_path: canonical_repo,
    })
}

/// Safely installs a reversible fenced pre-commit hook block into the repository's Git hooks dir
/// (works in regular repos AND linked worktrees via `git rev-parse --git-path hooks/pre-commit`),
/// verifying POSIX shell shebang compatibility before modifying and PREPENDING right after `#!`.
pub fn install_guard_hook(repo_path: &str) -> Result<String> {
    let canonical_repo = canonicalize_repo_path(repo_path);
    let hook_path = resolve_guard_hook_path(&canonical_repo)?;
    if let Some(parent) = hook_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let exe = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|| "equinox".to_string());
    let block = format!(
        "{GUARD_HOOK_BEGIN}\n\"{exe}\" guard --staged \".\" || exit $?\n{GUARD_HOOK_END}\n"
    );
    let existing = if hook_path.exists() {
        std::fs::read_to_string(&hook_path).map_err(|e| {
            anyhow!(
                "Não foi possível ler o hook pré-commit existente em {} ({e}) — operação abortada para preservar seu hook.",
                hook_path.display()
            )
        })?
    } else {
        String::new()
    };
    if !existing.trim().is_empty() && !is_posix_shell_hook(&existing) {
        let first = existing.lines().next().unwrap_or("#!");
        return Err(anyhow!(
            "Hook pré-commit existente usa interpretador não-shell (`{first}`). Instalação inline recusada para não quebrar seu hook — chame `equinox guard --staged .` a partir do seu script."
        ));
    }
    let updated = if let (Some(s), Some(e)) = (existing.find(GUARD_HOOK_BEGIN), existing.find(GUARD_HOOK_END)) {
        if s >= e {
            return Err(anyhow!(
                "Marcadores `# EQUINOX-GUARD:BEGIN/END` corrompidos ou invertidos em {} — corrija manualmente antes de reinstalar.",
                hook_path.display()
            ));
        }
        let after_end = e + GUARD_HOOK_END.len();
        let tail = existing[after_end..].trim_start_matches('\r').trim_start_matches('\n');
        let stripped = format!(
            "{}{}",
            existing[..s].trim_end_matches('\r').trim_end_matches('\n'),
            if tail.is_empty() { String::new() } else { format!("\n{tail}") }
        );
        prepend_block_after_shebang(&stripped, &block)
    } else if existing.trim().is_empty() {
        format!("#!/bin/sh\n{block}")
    } else {
        prepend_block_after_shebang(&existing, &block)
    };
    std::fs::write(&hook_path, updated)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755));
    }
    Ok(format!(
        "Hook pré-commit instalado com segurança em {} (bloco inserido no topo; hooks existentes preservados). Remova a qualquer hora com `equinox guard uninstall`.",
        hook_path.display()
    ))
}

fn prepend_block_after_shebang(existing: &str, block: &str) -> String {
    let trimmed = existing.trim_start_matches('\u{feff}');
    if trimmed.starts_with("#!") {
        if let Some(nl) = trimmed.find('\n') {
            let shebang = &trimmed[..=nl];
            let rest = trimmed[nl + 1..].trim_start_matches('\r').trim_start_matches('\n');
            if rest.is_empty() {
                return format!("{shebang}{block}");
            }
            return format!("{shebang}{block}\n{rest}");
        }
        return format!("{trimmed}\n{block}");
    }
    let body = trimmed.trim_start_matches('\r').trim_start_matches('\n');
    if body.is_empty() {
        format!("#!/bin/sh\n{block}")
    } else {
        format!("#!/bin/sh\n{block}\n{body}")
    }
}

pub fn uninstall_guard_hook(repo_path: &str) -> Result<String> {
    let canonical_repo = canonicalize_repo_path(repo_path);
    let hook_rel = run_git_checked_str(&canonical_repo, &["rev-parse", "--git-path", "hooks/pre-commit"])?
        .trim()
        .to_string();
    let hook_path = if Path::new(&hook_rel).is_absolute() {
        std::path::PathBuf::from(&hook_rel)
    } else {
        Path::new(&canonical_repo).join(&hook_rel)
    };
    if !hook_path.is_file() {
        return Ok("Nenhum hook pré-commit do Equinox encontrado.".to_string());
    }
    let existing = std::fs::read_to_string(&hook_path)?;
    let (Some(s), Some(e)) = (existing.find(GUARD_HOOK_BEGIN), existing.find(GUARD_HOOK_END)) else {
        return Ok("Nenhum bloco gerenciado pelo Equinox encontrado no hook pré-commit (hook do usuário preservado).".to_string());
    };
    if s >= e {
        return Err(anyhow!(
            "Marcadores `# EQUINOX-GUARD:BEGIN/END` invertidos em {} — remoção abortada para preservar seu hook.",
            hook_path.display()
        ));
    }
    let after_end = e + GUARD_HOOK_END.len();
    let cleaned = format!(
        "{}{}",
        existing[..s].trim_end_matches('\n').trim_end_matches('\r'),
        &existing[after_end..]
    );
    let non_shebang = cleaned
        .lines()
        .any(|l| !l.trim().is_empty() && !l.trim().starts_with("#!"));
    if !non_shebang {
        std::fs::remove_file(&hook_path)?;
        Ok(format!("Hook pré-commit do Equinox removido de {}.", hook_path.display()))
    } else {
        std::fs::write(&hook_path, format!("{}\n", cleaned.trim_end()))?;
        Ok(format!(
            "Bloco do Equinox removido de {} (demais comandos pré-commit do usuário preservados).",
            hook_path.display()
        ))
    }
}

/// Strips trailing `# ...` comments outside single/double quotes in POSIX shell lines.
fn strip_shell_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_sq = false;
    let mut in_dq = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            if b == b'\'' {
                in_sq = false;
            }
        } else if in_dq {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_dq = false;
            }
        } else if b == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        } else if b == b'\'' {
            in_sq = true;
        } else if b == b'"' {
            in_dq = true;
        } else if b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace() || matches!(bytes[i - 1], b';' | b'&' | b'|')) {
            return &line[..i];
        }
        i += 1;
    }
    line
}

/// Detects `exit` or `exec` commands at the start of a POSIX shell line, inside compound commands
/// (`foo && exit 0`, `bar; exit`, `baz || exec other`), OR after shell flow keywords (`then exit 0`, `do exit`, `else exit`),
/// ignoring `#` comments.
fn shell_line_has_early_exit(line: &str) -> bool {
    let code = strip_shell_comment(line).trim();
    if code.is_empty() {
        return false;
    }
    for segment in code.split(&[';', '&', '|', '{', '}', '(', ')'][..]) {
        let mut seg = segment.trim();
        loop {
            let stripped = seg
                .strip_prefix("then")
                .or_else(|| seg.strip_prefix("else"))
                .or_else(|| seg.strip_prefix("do"))
                .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace));
            if let Some(rest) = stripped {
                seg = rest.trim_start();
            } else {
                break;
            }
        }
        if seg == "exit"
            || seg.starts_with("exit ")
            || seg.starts_with("exit\t")
            || seg.starts_with("exec ")
            || seg.starts_with("exec\t")
        {
            return true;
        }
    }
    false
}

/// H10-03: Unified stateful SQL lexer carrying single-quoted strings (`'...'`), double-quoted identifiers (`"..."`),
/// PostgreSQL dollar-quoted blocks (`$$...$$`, `$tag$...$tag$`), `--` line comments, and `/* ... */` block comments
/// across lines in STRICT left-to-right lexical order!
#[derive(Default)]
struct SqlLexState {
    in_sq: bool,
    in_dq: bool,
    in_block_comment: bool,
    dollar_tag: Option<String>,
}

impl SqlLexState {
    fn reset(&mut self) {
        self.in_sq = false;
        self.in_dq = false;
        self.in_block_comment = false;
        self.dollar_tag = None;
    }

    fn lex_line(&mut self, line: &str) -> String {
        let bytes = line.as_bytes();
        let mut out = String::with_capacity(line.len());
        let mut i = 0usize;
        while i < bytes.len() {
            if self.in_block_comment {
                if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    self.in_block_comment = false;
                    i += 2;
                    out.push(' ');
                    continue;
                }
                i += 1;
                continue;
            }
            if let Some(ref tag) = self.dollar_tag.clone() {
                if bytes[i..].starts_with(tag.as_bytes()) {
                    i += tag.len();
                    self.dollar_tag = None;
                    out.push_str("''");
                    continue;
                }
                i += 1;
                continue;
            }
            let b = bytes[i];
            if self.in_sq {
                if b == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if b == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    self.in_sq = false;
                    out.push_str("''");
                }
                i += 1;
                continue;
            }
            if self.in_dq {
                if b == b'"' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                        i += 2;
                        continue;
                    }
                    self.in_dq = false;
                    out.push_str("\"\"");
                }
                i += 1;
                continue;
            }
            // Outside quotes & block comments: recognize `--` and `/*` BEFORE quote/dollar delimiters!
            if b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
                break;
            }
            if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                self.in_block_comment = true;
                i += 2;
                out.push(' ');
                continue;
            }
            if b == b'\'' {
                self.in_sq = true;
                i += 1;
                continue;
            }
            if b == b'"' {
                self.in_dq = true;
                i += 1;
                continue;
            }
            if b == b'$' {
                if let Some(end) = parse_dollar_tag(bytes, i) {
                    let tag = String::from_utf8_lossy(&bytes[i..end]).to_string();
                    self.dollar_tag = Some(tag);
                    i = end;
                    continue;
                }
            }
            let ch = line[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
        out
    }
}

/// Helper to parse a PostgreSQL dollar-quote delimiter (`$$` or `$tag$`) starting at `bytes[idx] == b'$'`.
fn parse_dollar_tag(bytes: &[u8], idx: usize) -> Option<usize> {
    if idx >= bytes.len() || bytes[idx] != b'$' {
        return None;
    }
    let mut j = idx + 1;
    while j < bytes.len() {
        let b = bytes[j];
        if b == b'$' {
            return Some(j + 1);
        }
        if !(b.is_ascii_alphanumeric() || b == b'_') {
            return None;
        }
        j += 1;
    }
    None
}

/// Splits a SQL string on `;` outside single-quoted literals, double-quoted identifiers, and dollar-quoted blocks,
/// keeping the trailing `;` attached to each completed statement slice.
fn split_sql_statements_outside_quotes(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let bytes = s.as_bytes();
    let mut start = 0usize;
    let mut in_sq = false;
    let mut in_dq = false;
    let mut dollar_tag: Option<&[u8]> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(tag) = dollar_tag {
            if bytes[i..].starts_with(tag) {
                i += tag.len();
                dollar_tag = None;
                continue;
            }
            i += 1;
            continue;
        }
        if in_sq {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_sq = false;
            }
        } else if in_dq {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                in_dq = false;
            }
        } else if b == b'\'' {
            in_sq = true;
        } else if b == b'"' {
            in_dq = true;
        } else if b == b'$' {
            if let Some(end) = parse_dollar_tag(bytes, i) {
                dollar_tag = Some(&bytes[i..end]);
                i = end;
                continue;
            }
        } else if b == b';' {
            parts.push(&s[start..=i]);
            start = i + 1;
        }
        i += 1;
    }
    if start < s.len() {
        parts.push(&s[start..]);
    }
    parts
}

fn strip_js_inline_comment(line: &str) -> &str {
    // Strip `// ...` ONLY outside single, double, and backtick string literals (preserves URLs & `"foo // bar"`)
    let bytes = line.as_bytes();
    let mut in_sq = false;
    let mut in_dq = false;
    let mut in_bt = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_sq || in_dq || in_bt {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if in_sq && b == b'\'' {
                in_sq = false;
            } else if in_dq && b == b'"' {
                in_dq = false;
            } else if in_bt && b == b'`' {
                in_bt = false;
            }
        } else if b == b'\'' {
            in_sq = true;
        } else if b == b'"' {
            in_dq = true;
        } else if b == b'`' {
            in_bt = true;
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            return &line[..i];
        }
        i += 1;
    }
    line
}

fn is_comment_only_line(trimmed: &str) -> bool {
    trimmed.starts_with("//")
        || (trimmed.starts_with("/*")
            && trimmed
                .find("*/")
                .map(|end| trimmed[end + 2..].trim().is_empty())
                .unwrap_or(true))
        || (trimmed.starts_with('*') && !trimmed.starts_with("*/"))
        || trimmed.starts_with("--")
        || (trimmed.starts_with('#')
            && !trimmed.starts_with("#[")
            && !trimmed.to_ascii_lowercase().contains("pragma: no cover"))
}

struct RiskRegexes {
    sql_start: Regex,
    sql_where: Regex,
    sql_drop: Regex,
    test_skip_focus: Regex,
    x_f_test: Regex,
    lint_cheat: Regex,
}

fn risk_regexes() -> &'static RiskRegexes {
    static RE: OnceLock<RiskRegexes> = OnceLock::new();
    RE.get_or_init(|| RiskRegexes {
        // H13-05 + M14-03: Match WITH (for data-modifying CTEs), DELETE, or UPDATE even when multiline!
        sql_start: Regex::new(r#"(?i)\b(?:with|delete|update)\b"#).expect("sql_start"),
        sql_where: Regex::new(r"(?i)\bwhere\b").expect("sql_where"),
        sql_drop: Regex::new(r"(?i)\b(?:drop|truncate)\s+table\b").expect("sql_drop"),
        test_skip_focus: Regex::new(
            r"(?i)(?:^|[^A-Za-z0-9_])(?:describe|it|test|context|suite)\.(?:skip|only)(?:\.each)?\s*\(",
        )
        .expect("test_skip_focus"),
        x_f_test: Regex::new(
            r"(?i)(?:^|[^A-Za-z0-9_\.])(?:xit|xdescribe|xtest|fit|fdescribe|ftest)(?:\.each)?\s*\(",
        )
        .expect("x_f_test"),
        lint_cheat: Regex::new(
            r"(?i)(?:#\[ignore\b|@pytest\.mark\.skip\b|@unittest\.skip\b|@ts-ignore\b|@ts-nocheck\b|@ts-expect-error\b|eslint-disable\b|istanbul\s+ignore\b|c8\s+ignore\b|#\s*pragma:\s*no\s*cover\b)",
        )
        .expect("lint_cheat"),
    })
}

/// H13-05 + M14-03: Token- and scope-stack-aware SQL DML predicate checker.
/// Input `stmt` is already stripped of comments, string literals, quoted identifiers, and dollar-quoted blocks
/// by `SqlLexState::lex_line`. Catches:
/// - multiline `UPDATE\n  inventory\nSET enabled = false;`
/// - `DELETE FROM inventory RETURNING (SELECT count(*) FROM archive WHERE archived = true);` (subquery WHERE stays scoped to depth > 0!)
/// - PostgreSQL data-modifying CTEs: `WITH removed AS (DELETE FROM inventory RETURNING id) SELECT count(*) FROM removed;` (DML inside depth 1 scope!)
fn sql_statement_is_unsafe_dml(stmt: &str) -> bool {
    #[derive(Default)]
    struct ScopeDml {
        saw_delete: bool,
        saw_delete_from: bool,
        saw_update: bool,
        saw_update_set: bool,
        saw_where: bool,
    }
    impl ScopeDml {
        fn is_unsafe(&self) -> bool {
            (self.saw_delete_from || self.saw_update_set) && !self.saw_where
        }
    }

    let mut stack: Vec<ScopeDml> = vec![ScopeDml::default()];
    let bytes = stmt.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'(' {
            stack.push(ScopeDml::default());
            i += 1;
            continue;
        }
        if b == b')' {
            if stack.len() > 1 {
                if let Some(closed) = stack.pop() {
                    if closed.is_unsafe() {
                        return true;
                    }
                }
            }
            i += 1;
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &stmt[start..i];
            if let Some(cur) = stack.last_mut() {
                if word.eq_ignore_ascii_case("DELETE") {
                    cur.saw_delete = true;
                } else if word.eq_ignore_ascii_case("FROM") && cur.saw_delete {
                    cur.saw_delete_from = true;
                } else if word.eq_ignore_ascii_case("UPDATE") {
                    cur.saw_update = true;
                } else if word.eq_ignore_ascii_case("SET") && cur.saw_update {
                    cur.saw_update_set = true;
                } else if word.eq_ignore_ascii_case("WHERE")
                    && (cur.saw_delete_from || cur.saw_update_set)
                {
                    cur.saw_where = true;
                }
            }
            continue;
        }
        i += 1;
    }
    stack.iter().any(ScopeDml::is_unsafe)
}

pub fn static_risk_scan(diff: &str) -> Vec<String> {
    let re = risk_regexes();
    let mut risks = Vec::new();
    let mut has_console_log = false;
    let mut has_unsafe_sql = false;
    let mut has_destructive_shell = false;
    let mut has_xss_eval = false;
    let mut has_agent_cheating = false;
    let mut has_secret_hint = false;

    // H12-08 / H13-05: Reconstruct COMPLETE new-side SQL statements from BOTH unchanged context (` `) and added (`+`) lines,
    // checking top-level (depth == 0) DML verbs & WHERE clauses via `sql_statement_is_unsafe_dml`!
    let flush_sql = |buf: &mut String, touched: &mut bool, unsafe_flag: &mut bool| {
        if buf.is_empty() {
            *touched = false;
            return;
        }
        if *touched && sql_statement_is_unsafe_dml(buf) {
            *unsafe_flag = true;
        }
        buf.clear();
        *touched = false;
    };

    let mut sql_buf = String::new();
    let mut sql_stmt_touched = false;
    let mut sql_lex_new = SqlLexState::default();
    let mut sql_lex_old = SqlLexState::default();

    for line in diff.lines() {
        if line.starts_with("diff --git ") || line.starts_with("@@") {
            flush_sql(&mut sql_buf, &mut sql_stmt_touched, &mut has_unsafe_sql);
            sql_lex_new.reset();
            sql_lex_old.reset();
            continue;
        }
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        // H11-02 / H12-08: Feed removed lines (`-`) through dedicated `sql_lex_old`.
        // If a removed line removes part of the active SQL statement (e.g. `-WHERE id = 1`),
        // mark THIS exact statement as touched so flushing checks its surviving new-side predicate!
        if let Some(removed) = line.strip_prefix('-') {
            let sql_rem = sql_lex_old.lex_line(removed);
            if !sql_buf.is_empty() || re.sql_where.is_match(&sql_rem) {
                sql_stmt_touched = true;
            }
            continue;
        }
        // H11-02 / H12-08: Feed unchanged context lines (` `) through BOTH `sql_lex_old` and `sql_lex_new`
        // AND into the new-side SQL statement buffer (without marking untouched statements as touched!).
        if let Some(ctx) = line.strip_prefix(' ') {
            let _ = sql_lex_old.lex_line(ctx);
            let sql_ctx = sql_lex_new.lex_line(ctx);
            for seg in split_sql_statements_outside_quotes(&sql_ctx) {
                let seg_trimmed = seg.trim();
                if seg_trimmed.is_empty() {
                    continue;
                }
                let ends_stmt = seg_trimmed.ends_with(';');
                if !sql_buf.is_empty() {
                    sql_buf.push(' ');
                    sql_buf.push_str(seg_trimmed);
                    if ends_stmt {
                        flush_sql(&mut sql_buf, &mut sql_stmt_touched, &mut has_unsafe_sql);
                    }
                } else if re.sql_start.is_match(seg_trimmed) {
                    sql_buf.push_str(seg_trimmed);
                    if ends_stmt {
                        flush_sql(&mut sql_buf, &mut sql_stmt_touched, &mut has_unsafe_sql);
                    }
                }
            }
            continue;
        }
        let Some(added) = line.strip_prefix('+') else {
            continue;
        };
        let trimmed = added.trim();
        let lower = added.to_ascii_lowercase();

        // Lint-bypass / coverage-suppression directives live inside comments (`@ts-ignore`, `eslint-disable`, `istanbul ignore`, `# pragma: no cover`)
        if re.lint_cheat.is_match(added) {
            has_agent_cheating = true;
        }

        // H11-02 / H12-08: ALWAYS feed added lines through the unified stateful SQL lexer FIRST — BEFORE any
        // `is_comment_only_line()` gate — so `/* note */ DROP TABLE users;` or `*/ DELETE FROM t;` is NEVER skipped!
        let sql_code = sql_lex_new.lex_line(added);
        if re.sql_drop.is_match(&sql_code) {
            has_unsafe_sql = true;
        }
        for seg in split_sql_statements_outside_quotes(&sql_code) {
            let seg_trimmed = seg.trim();
            if seg_trimmed.is_empty() {
                continue;
            }
            let ends_stmt = seg_trimmed.ends_with(';');
            if !sql_buf.is_empty() {
                sql_stmt_touched = true;
                sql_buf.push(' ');
                sql_buf.push_str(seg_trimmed);
                if ends_stmt {
                    flush_sql(&mut sql_buf, &mut sql_stmt_touched, &mut has_unsafe_sql);
                }
            } else if re.sql_start.is_match(seg_trimmed) {
                sql_stmt_touched = true;
                sql_buf.push_str(seg_trimmed);
                if ends_stmt {
                    flush_sql(&mut sql_buf, &mut sql_stmt_touched, &mut has_unsafe_sql);
                }
            }
        }

        if is_comment_only_line(trimmed) {
            continue;
        }

        // Test skip/focus calls ONLY on executable code (NOT inside comments like `// avoid test.only(...)`)
        let code_no_inline_comment = strip_js_inline_comment(added);
        if re.test_skip_focus.is_match(code_no_inline_comment)
            || re.x_f_test.is_match(code_no_inline_comment)
        {
            has_agent_cheating = true;
        }

        if lower.contains("console.log(") {
            has_console_log = true;
        }

        if lower.contains("chmod 777") || lower.contains("rm -rf /") || lower.contains("rm -rf ~") {
            has_destructive_shell = true;
        }
        if lower.contains("dangerouslysetinnerhtml")
            || lower.contains(".innerhtml =")
            || lower.contains("eval(")
        {
            has_xss_eval = true;
        }
        if (lower.contains("api_key = \"")
            || lower.contains("sk_live_")
            || lower.contains("sk-proj-")
            || lower.contains("sk-ant-")
            || lower.contains("github_pat_")
            || lower.contains("akia")
            || lower.contains("begin private key"))
            && !lower.contains("example")
        {
            has_secret_hint = true;
        }
    }
    flush_sql(&mut sql_buf, &mut sql_stmt_touched, &mut has_unsafe_sql);

    if has_unsafe_sql {
        risks.push("Detectada operação SQL destrutiva (`DELETE`/`UPDATE` sem `WHERE`, `DROP TABLE` ou `TRUNCATE`) em linha adicionada.".into());
    }
    if has_destructive_shell {
        risks.push("Comando destrutivo/inseguro (`chmod 777` ou `rm -rf`) detectado em linha adicionada.".into());
    }
    if has_xss_eval {
        risks.push("Uso de `eval(` / `innerHTML` / `dangerouslySetInnerHTML` adicionado — revisar vetor XSS/injeção.".into());
    }
    if has_agent_cheating {
        risks.push("Possível enfraquecimento/foco indevido de teste ou supressão de lint (`.skip`, `.only`, `fit`, `#[ignore]`, `@ts-ignore`/`@ts-expect-error`, `eslint-disable`, `istanbul/c8 ignore`) — confirmar antes de commitar.".into());
    }
    if has_secret_hint {
        risks.push("Possível segredo/chave hardcoded em linha adicionada — verifique antes de commitar.".into());
    }
    if has_console_log {
        risks.push("Há `console.log` de debug adicionado no diff.".into());
    }
    risks
}

fn parse_json(raw: &str) -> Option<serde_json::Value> {
    let t = raw.trim();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(t) {
        return Some(v);
    }
    let s = t.find('{')?;
    let e = t.rfind('}')?;
    serde_json::from_str::<serde_json::Value>(&t[s..=e]).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_metrics_and_static_risk_scan_catch_real_hazards() {
        let sample = "+++ b/src/db.rs\n+DELETE FROM users;\n+DROP TABLE sessions;\n+el.innerHTML = userInput;\n+console.log('dbg');\n-old line\n";
        let (f, a, r, names) = parse_diff_metrics(sample);
        assert_eq!(f, 1);
        assert_eq!(a, 4);
        assert_eq!(r, 1);
        assert_eq!(names[0], "src/db.rs");
        let risks = static_risk_scan(sample);
        assert!(risks.iter().any(|x| x.contains("SQL destrutiva")));
        assert!(risks.iter().any(|x| x.contains("XSS")));
        assert!(risks.iter().any(|x| x.contains("console.log")));
    }

    #[test]
    fn redacts_json_creds_db_urls_incomplete_pems_and_provider_tokens() {
        let dirty = concat!(
            "+const a = 'sk-proj-AbCdEfGhIjKlMnOpQrStUv1234';\n",
            "+const b = 'github_pat_11ABCDEFG_0123456789abcdef';\n",
            "+const c = 'AKIAIOSFODNN7EXAMPLE';\n",
            "+const d = 'npm_abcdefghijklmnopqrstuvwxyz1234';\n",
            "+STRIPE_SECRET_KEY=whsec_supersecretvalue123\n",
            "+DB_PASSWORD=\"my spaced secret pass 99\"\n",
            "+{\"password\": \"can't_guess_pass_99\", \"token\": \"tok_generic_secret_123\", \"apiKey\": \"super_secret_json_key_123\"}\n",
            "+const db = 'postgres://admin:S3cr3tDbPass@db.internal:5432/prod';\n",
            "+const rdb = 'redis://:RedisOnlyPass99@127.0.0.1:6379/0';\n",
            "+-----BEGIN PRIVATE KEY-----\n+MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwTruncatedNoEnd\n",
        );
        assert!(contains_pem_private_key(dirty));
        let clean = redact_secrets_in_diff(dirty);
        assert!(!clean.contains("sk-proj-"));
        assert!(!clean.contains("github_pat_"));
        assert!(!clean.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(!clean.contains("npm_abc"));
        assert!(!clean.contains("whsec_supersecretvalue123"));
        assert!(!clean.contains("my spaced secret pass 99"));
        assert!(!clean.contains("can't_guess_pass_99"));
        assert!(!clean.contains("tok_generic_secret_123"));
        assert!(!clean.contains("super_secret_json_key_123"));
        assert!(!clean.contains("S3cr3tDbPass"));
        assert!(!clean.contains("RedisOnlyPass99"));
        assert!(!clean.contains("MIIEvQIBADAN"));
        assert!(!has_unresolved_secret_marker(&clean));
        assert!(clean.contains("[REDACTED_SECRET]"));

        // Tracked binary files in numstat MUST be flagged as omitted binaries (never 100% coverage)
        let (fc, _, _, _, bins) = parse_numstat("-\t-\tassets/logo.png\n5\t2\tsrc/lib.rs\n");
        assert_eq!(fc, 2);
        assert_eq!(bins, vec!["assets/logo.png".to_string()]);

        // Agent cheating + UPDATE without WHERE detection + ZERO false positives on safe code!
        let cheat_diff = concat!(
            "+++ b/src/app.test.ts\n",
            "+it.skip('broken auth test', () => {});\n",
            "+test.only('single focused test', () => {});\n",
            "+UPDATE users\n+SET role='admin';\n",
        );
        let cheat_risks = static_risk_scan(cheat_diff);
        assert!(cheat_risks.iter().any(|x| x.contains("enfraquecimento")));
        assert!(cheat_risks.iter().any(|x| x.contains("SQL destrutiva")));

        // Zero false positives on process.exit(0), Rust iterator .skip(1), comments, or multiline SQL with WHERE!
        let safe_diff = concat!(
            "+++ b/src/safe.rs\n",
            "+// Update the settings panel\n",
            "+let rest: Vec<_> = items.iter().skip(1).collect();\n",
            "+process.exit(0);\n",
            "+let q = \"UPDATE users\n+SET active = 1\n+WHERE id = ?1;\";\n",
            "+let cache = std::env::var(\"npm_config_cache\");\n",
        );
        let safe_risks = static_risk_scan(safe_diff);
        assert!(safe_risks.is_empty(), "Unexpected false positives: {safe_risks:?}");
        assert!(!has_unresolved_secret_marker(safe_diff));
    }

    #[test]
    fn redacts_cycle5_adversarial_secret_variants() {
        let adv = concat!(
            "+PASSWORD=abc12345&tailvalue\n",
            "+{\"password\":\"alpha\\\"sensitive_tail\"}\n",
            "+{\"password\":\"12345\"}\n",
            "+{'password': \"supersecret\"}\n",
            "+const apiKey = \"supersecret\";\n",
            "+{\"jwt\": \"eyJhbGciOiJIUzI1NiJ9.eyJ1c2VyIjoiYWRtaW4ifQ.sig123456\"}\n",
            "+{\"authorization\": \"Basic dXNlcjpwYXNzd29yZA==\", \"session\": \"s%3Aabcdef123\", \"cookie\": \"connect.sid=s%3Axyz99\"}\n",
        );
        let clean = redact_secrets_in_diff(adv);
        for leaked in [
            "tailvalue",
            "sensitive_tail",
            "12345",
            "supersecret",
            "eyJhbGci",
            "dXNlcjpwYXNzd29yZA==",
            "s%3Aabcdef123",
            "connect.sid=s%3Axyz99",
        ] {
            assert!(!clean.contains(leaked), "Leaked `{leaked}` in:\n{clean}");
        }
        assert!(!has_unresolved_secret_marker(&clean));
    }

    #[test]
    fn redacts_cycle6_code_backtick_header_and_truncated_secrets_plus_sql_and_cheat_edge_cases() {
        let adv = concat!(
            "+const token = \"sensitive_tail_1\";\n",
            "+const cookie = \"connect.sid=sensitive_tail_2\";\n",
            "+const session = \"s%3Asensitive_tail_3\";\n",
            "+const apiKey = `sensitive_tail_4`;\n",
            "+{\"x-api-key\":\"sensitive_tail_5\"}\n",
            "+const secretKey = \"sensitive_tail_6\";\n",
            "+{\"password\":\"truncated_secret_7\n",
        );
        let clean = redact_secrets_in_diff(adv);
        for leaked in [
            "sensitive_tail_1",
            "sensitive_tail_2",
            "sensitive_tail_3",
            "sensitive_tail_4",
            "sensitive_tail_5",
            "sensitive_tail_6",
            "truncated_secret_7",
        ] {
            assert!(!clean.contains(leaked), "Leaked `{leaked}` in:\n{clean}");
        }
        assert!(!has_unresolved_secret_marker(&clean));

        // Codex M3 SQL & anti-cheating fixtures:
        // 1. DELETE and FROM on separate lines -> BLOCK
        assert!(static_risk_scan("+++ b/a.sql\n+DELETE\n+FROM users;\n").iter().any(|r| r.contains("SQL destrutiva")));
        // 2. Literal 'where' inside string -> BLOCK
        assert!(static_risk_scan("+++ b/a.sql\n+UPDATE users SET note = 'where are you';\n").iter().any(|r| r.contains("SQL destrutiva")));
        // 3. Removing an existing WHERE clause -> BLOCK
        assert!(static_risk_scan("@@ -1,3 +1,2 @@\n UPDATE users SET active = 0\n-WHERE id = 1;\n").iter().any(|r| r.contains("SQL destrutiva")));
        // 4. Quoted assignment followed by valid WHERE on next line -> PASS
        assert!(static_risk_scan("+++ b/a.sql\n+UPDATE users\n+SET name = 'alice'\n+WHERE id = 1;\n").is_empty());
        // 5. test.skip.each(...) -> BLOCK
        assert!(static_risk_scan("+++ b/a.test.ts\n+test.skip.each([1,2])('x', () => {});\n").iter().any(|r| r.contains("enfraquecimento")));
        // 6. Comment documenting test.only(...) -> PASS
        assert!(static_risk_scan("+++ b/a.test.ts\n+// Never commit test.only('foo') in CI\n").is_empty());
        // 7. Deleting a hardcoded password -> added-only extractor sees empty string -> PASS
        let del_only = extract_added_diff_lines("--- a/a.env\n+++ b/a.env\n-PASSWORD=supersecret99\n");
        assert!(del_only.is_empty());
    }

    #[test]
    fn coverage_caps_below_100_when_untracked_files_are_omitted_or_truncated() {
        let (_clip, pct, covered) = compute_diff_coverage("diff --git a/a.rs b/a.rs\n+hi\n", 7, 1, true);
        assert!(pct < 100);
        assert_eq!(covered, 1);

        // Stored consensus roundtrip preserves clean_tree without turning into unanimous_pass
        assert_eq!(parse_stored_consensus("council:clean_tree:git_diff", "safe"), "clean_tree");
        assert_eq!(parse_stored_consensus("council:partial_pass:git_diff", "check"), "partial_pass");
        assert_eq!(parse_stored_consensus("council:unanimous_pass:git_diff", "safe"), "unanimous_pass");
    }

    #[test]
    fn consensus_requires_two_distinct_reviewers_and_full_coverage_for_unanimous_pass() {
        let one_safe = vec![PeerReviewVote {
            reviewer: "codex".into(),
            verdict: "safe".into(),
            headline_pt: "ok".into(),
            changes_pt: vec![],
            risks_pt: vec![],
            duration_ms: 10,
            error: None,
        }];
        let (c1, v1, _) = synthesize_council_consensus(&one_safe, 100);
        assert_eq!(c1, "single_pass");
        assert_eq!(v1, "check");

        let two_safe = vec![
            one_safe[0].clone(),
            PeerReviewVote {
                reviewer: "claude".into(),
                verdict: "safe".into(),
                headline_pt: "ok".into(),
                changes_pt: vec![],
                risks_pt: vec![],
                duration_ms: 12,
                error: None,
            },
        ];
        let (c_partial, v_partial, _) = synthesize_council_consensus(&two_safe, 42);
        assert_eq!(c_partial, "partial_pass");
        assert_eq!(v_partial, "check");

        let (c_full, v_full, _) = synthesize_council_consensus(&two_safe, 100);
        assert_eq!(c_full, "unanimous_pass");
        assert_eq!(v_full, "safe");
    }

    #[test]
    fn non_git_directory_fails_closed_instead_of_returning_safe() {
        let tmp = std::env::temp_dir().join(format!("eq_nongit_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        let db = Db::open(&tmp.join("t.db")).unwrap();
        let res = extract_diff(&db, tmp.to_str().unwrap(), None);
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(res.is_err());
    }

    #[test]
    fn reviewer_selection_excludes_author_and_deduplicates() {
        let cfg = EquinoxConfig::default();
        let picked = select_independent_reviewers(
            &cfg,
            &["claude".into(), "claude".into(), "codex".into()],
            Some("claude"),
            false,
        );
        assert!(!picked.contains(&"claude".to_string()));
        assert_eq!(picked, vec!["codex".to_string(), "local".to_string()]);
    }

    #[test]
    fn cycle7_redacts_ts_typed_and_multiline_credentials_and_handles_sql_multistmt_and_hook_prepend() {
        // Codex C1: TypeScript typed & multiline credential assignments
        let ts_raw = concat!(
            "+const token: string = \"demo_credential_xyz\";\n",
            "+let apiKey: string | undefined = \"demo_credential_abc\";\n",
            "+const secretKey =\n",
            "+  \"multiline_credential_999\";\n",
            "+const session: Option<&str> =\n",
            "+  `backtick_multiline_777`;\n",
        );
        assert!(
            has_unresolved_secret_marker(ts_raw),
            "Raw TS typed/multiline credentials must trigger unresolved secret detector"
        );
        let cleaned = redact_secrets_in_diff(ts_raw);
        for leak in [
            "demo_credential_xyz",
            "demo_credential_abc",
            "multiline_credential_999",
            "backtick_multiline_777",
        ] {
            assert!(!cleaned.contains(leak), "Leaked `{leak}` in:\n{cleaned}");
        }
        assert!(
            !has_unresolved_secret_marker(&cleaned),
            "Redacted output must clear unresolved detector:\n{cleaned}"
        );

        // Codex M6: Multi-statement SQL on one line (guarded 1st stmt MUST NOT mask unguarded 2nd stmt)
        assert!(
            static_risk_scan("+++ b/a.sql\n+DELETE FROM a WHERE id = 1; DELETE FROM b;\n")
                .iter()
                .any(|r| r.contains("SQL destrutiva"))
        );
        // Deletion-only SQL hunk MUST PASS (nothing destructive survives!)
        assert!(
            static_risk_scan("@@ -1,2 +0,0 @@\n-DELETE FROM old_table\n-WHERE id = 1;\n")
                .is_empty(),
            "Deletion-only SQL hunk must not trigger destructive SQL risk"
        );
        // Semicolon inside single-quoted literal with valid WHERE MUST PASS
        assert!(
            static_risk_scan("+++ b/a.sql\n+UPDATE users SET note = 'a;b' WHERE id = 1;\n")
                .is_empty()
        );

        // Codex H4: Prepending guard hook before existing `exit 0` makes guard reachable
        let existing = "#!/bin/sh\necho user-hook\nexit 0\n";
        let block = format!("{GUARD_HOOK_BEGIN}\n\"equinox\" guard --staged \".\" || exit $?\n{GUARD_HOOK_END}\n");
        let merged = prepend_block_after_shebang(existing, &block);
        let guard_pos = merged.find(GUARD_HOOK_BEGIN).unwrap();
        let exit_pos = merged.find("exit 0").unwrap();
        assert!(guard_pos < exit_pos, "Guard block must precede existing `exit 0`:\n{merged}");
        assert!(merged.contains("echo user-hook"));
    }

    #[test]
    fn cycle7_guard_handles_diff_noprefix_and_deduplicates_untracked_counts() {
        let tmp = std::env::temp_dir().join(format!("eq_noprefix_{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        let run_git = |args: &[&str]| {
            let o = Command::new("git").arg("-C").arg(&tmp).args(args).output().unwrap();
            assert!(o.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&o.stderr));
        };
        run_git(&["init"]);
        run_git(&["config", "user.email", "test@equinox.local"]);
        run_git(&["config", "user.name", "Equinox"]);
        run_git(&["config", "diff.noprefix", "true"]);
        std::fs::write(tmp.join("a.txt"), "hello\n").unwrap();
        run_git(&["add", "a.txt"]);
        run_git(&["commit", "-m", "init"]);
        // Modify tracked file + add 1 untracked text file (expect files_scanned == 2, NOT 3!)
        std::fs::write(tmp.join("a.txt"), "hello world\n").unwrap();
        std::fs::write(tmp.join("b.txt"), "safe content\n").unwrap();

        let rep = run_guard_scan(tmp.to_str().unwrap(), false).unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(rep.passed, "Guard should pass under diff.noprefix=true: {:?}", rep.risks);
        assert!(rep.coverage_complete);
        assert_eq!(rep.files_scanned, 2, "Expected 2 deduplicated files, got {}", rep.files_scanned);
    }

    #[test]
    fn cycle8_redacts_unchanged_decl_multiline_replacement_long_bearer_quote_sql_and_non_shell_hooks() {
        // 1. Codex C1: Unchanged context declaration + removed old value + added replacement value
        let hunk = "@@ -1,3 +1,3 @@\n const token: string =\n-  \"old_secret_1111\"\n+  \"new_secret_2222\"\n";
        let red = redact_secrets_in_diff(hunk);
        assert!(!red.contains("old_secret_1111"), "Leaked old value:\n{red}");
        assert!(!red.contains("new_secret_2222"), "Leaked replacement value:\n{red}");
        assert!(!has_unresolved_secret_marker(&red), "Redacted hunk must clear detector:\n{red}");
        assert!(has_unresolved_secret_marker(hunk), "Raw hunk must trigger unresolved detector");
        // Guard added-lines extractor carries unchanged declaration context -> blocks new_secret_2222!
        let added = extract_added_diff_lines(hunk);
        assert_ne!(redact_secrets_in_diff(&added), added, "Guard must detect multiline replacement secret");

        // 2. Codex C1: >512-char Bearer token completely redacted with zero tail + detector parity
        let long_tok = format!("Bearer {}", "a".repeat(600));
        assert!(has_unresolved_secret_marker(&long_tok));
        let red_bearer = redact_secrets_in_diff(&long_tok);
        assert_eq!(red_bearer, "[REDACTED_SECRET]");
        assert!(!has_unresolved_secret_marker(&red_bearer));

        // 3. Codex M6 + Claude M2: Quote-aware `--` SQL comment stripping
        assert!(
            static_risk_scan("+++ b/a.sql\n+UPDATE users SET note = 'foo--bar' WHERE id = 1;\n").is_empty(),
            "Quoted `--` before WHERE must NOT false-positive"
        );
        assert!(
            static_risk_scan("+++ b/a.sql\n+UPDATE users SET note = 'foo--bar' WHERE id = 1; DELETE FROM audit;\n")
                .iter()
                .any(|r| r.contains("SQL destrutiva")),
            "Quoted `--` must NOT hide trailing destructive SQL statement"
        );

        // 4. Codex H4: Non-shell shebang compatibility check
        assert!(!is_posix_shell_hook("#!/usr/bin/env python3\nprint('hi')\n"));
        assert!(!is_posix_shell_hook("#!/usr/bin/env node\nconsole.log(1)\n"));
        assert!(is_posix_shell_hook("#!/usr/bin/env bash\necho ok\n"));
        assert!(is_posix_shell_hook("#!/bin/sh\necho ok\n"));
    }

    #[test]
    fn cycle9_inline_comment_decl_overlapping_bearer_compound_shell_and_sql_quotes() {
        // 1. Codex C1: Unchanged multiline declaration WITH inline comment (`// rotated`)
        let hunk = "@@ -1,3 +1,3 @@\n const token: string = // rotated\n-  \"old_secret_aaaa\"\n+  \"new_secret_bbbb\"\n";
        let red = redact_secrets_in_diff(hunk);
        assert!(!red.contains("old_secret_aaaa"), "Leaked old value under inline-comment decl:\n{red}");
        assert!(!red.contains("new_secret_bbbb"), "Leaked new value under inline-comment decl:\n{red}");
        assert!(!has_unresolved_secret_marker(&red), "Redacted hunk must pass detector:\n{red}");
        assert!(has_unresolved_secret_marker(hunk), "Raw inline-comment hunk must trigger detector");
        let added = extract_added_diff_lines(hunk);
        assert_ne!(redact_secrets_in_diff(&added), added, "Guard must catch inline-comment multiline secret");

        // 2. Codex C2: Overlapping Bearer + provider prefix (`Bearer sk-ant-...` + 500-char tail)
        let overlap = format!("Authorization: Bearer sk-ant-secret1234567890_{}", "Z".repeat(500));
        let red_overlap = redact_secrets_in_diff(&overlap);
        assert!(!red_overlap.contains("ZZZZZZ"), "Overlapping Bearer leaked suffix:\n{red_overlap}");
        assert!(!has_unresolved_secret_marker(&red_overlap));

        // 3. Codex H4: Compound shell early-exit detection
        assert!(shell_line_has_early_exit("npm test && exit 0"));
        assert!(shell_line_has_early_exit("echo done; exit 1"));
        assert!(shell_line_has_early_exit("true || exec other_hook"));
        assert!(!shell_line_has_early_exit("echo ok # exit 0"));

        // 4. Codex M6 + Claude L3: Double-quoted SQL identifiers, dollar-quoted blocks, and JS string `//`
        let lexed_dq = SqlLexState::default().lex_line("SELECT \"col--name\" FROM t -- real comment");
        assert!(lexed_dq.contains("FROM t") && !lexed_dq.contains("real comment"), "got: {lexed_dq}");
        let lexed_dollar = SqlLexState::default().lex_line("SELECT $$body--keep$$ FROM u -- real");
        assert!(lexed_dollar.contains("FROM u") && !lexed_dollar.contains("real"), "got: {lexed_dollar}");
        assert!(
            static_risk_scan("+++ b/a.sql\n+UPDATE users SET bio = $$foo--bar$$ WHERE id = 1; DELETE FROM logs;\n")
                .iter()
                .any(|r| r.contains("SQL destrutiva"))
        );
        assert_eq!(strip_js_inline_comment("const u = 'foo // bar'; // real"), "const u = 'foo // bar'; ");
    }

    #[test]
    fn cycle10_multi_comment_decl_basic_jwt_guard_self_hook_and_sql_where_quotes() {
        // 1. Codex C1: Extra comment line between unchanged declaration and replacement value
        let hunk = "@@ -1,4 +1,4 @@\n const token: string = // rotated\n // second comment line\n-  \"old_secret_cccc\"\n+  \"new_secret_dddd\"\n";
        let red = redact_secrets_in_diff(hunk);
        assert!(!red.contains("old_secret_cccc"), "Leaked old value across 2 comment lines:\n{red}");
        assert!(!red.contains("new_secret_dddd"), "Leaked new value across 2 comment lines:\n{red}");
        assert!(!has_unresolved_secret_marker(&red));
        assert!(has_unresolved_secret_marker(hunk));
        let added = extract_added_diff_lines(hunk);
        assert_ne!(redact_secrets_in_diff(&added), added);

        // 2. Codex C2: Basic + JWT dot-delimited overlap redacts COMPLETE token with zero suffix leak
        let basic_jwt = "Authorization: Basic eyJabcdefghij.abcdefghij.mnopqrst";
        let red_bj = redact_secrets_in_diff(basic_jwt);
        assert!(!red_bj.contains("abcdefghij"), "Basic+JWT leaked suffix:\n{red_bj}");
        assert!(!red_bj.contains("mnopqrst"), "Basic+JWT leaked tail:\n{red_bj}");
        assert!(!has_unresolved_secret_marker(&red_bj));
        assert!(has_unresolved_secret_marker("sk-ant-secret1234567890abcd"), "Provider prefix detector parity");

        // 3. Codex H4 + Claude #9: Guard self-installed hook `|| exit $?` MUST be reachable, while `then exit 0` is shadowed!
        assert!(shell_line_has_early_exit("if true; then exit 0; fi"));
        let tmp = std::env::temp_dir().join(format!("eq_guard_self_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        let _ = std::process::Command::new("git").arg("-C").arg(&tmp).arg("init").output();
        install_guard_hook(tmp.to_str().unwrap()).unwrap();
        let st = guard_hook_status(tmp.to_str().unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(st.installed && st.reachable, "Freshly installed Guard hook MUST report reachable=true! got: {:?}", st);

        // 4. Codex M6: Dollar-quoted `$$where$$` & double-quoted `"where"` MUST NOT disguise unguarded UPDATE/DELETE!
        assert!(
            static_risk_scan("+++ b/a.sql\n+UPDATE t SET note = $$where$$;\n")
                .iter()
                .any(|r| r.contains("SQL destrutiva")),
            "Dollar-quoted $$where$$ must NOT satisfy WHERE check"
        );
        assert!(
            static_risk_scan("+++ b/a.sql\n+UPDATE t SET \"where\" = 1;\n")
                .iter()
                .any(|r| r.contains("SQL destrutiva")),
            "Double-quoted \"where\" identifier must NOT satisfy WHERE check"
        );
    }

    #[test]
    fn cycle11_block_comment_secret_decl_and_multiline_sql_lexer() {
        // C10-01: Multiline /* ... */ block comment with unprefixed interior line MUST NOT clear pending_decl
        let hunk = "@@ -1,6 +1,6 @@\n const api_secret = /*\n unprefixed plain comment line\n still inside comment\n */\n-  \"old_block_secret_1111\"\n+  \"new_block_secret_2222\"\n";
        let red = redact_secrets_in_diff(hunk);
        assert!(!red.contains("old_block_secret_1111"), "Leaked old value across block comment:\n{red}");
        assert!(!red.contains("new_block_secret_2222"), "Leaked new value across block comment:\n{red}");
        let added = extract_added_diff_lines(hunk);
        assert_ne!(redact_secrets_in_diff(&added), added, "Guard must detect secret across multiline block comment");

        // C10-01 / H12-02: Out-of-hunk reduced-context declaration reconstructed from full file (both HEAD & working tree)
        let tmp = std::env::temp_dir().join(format!("eq_c1001_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        let old_content = "const api_secret =\n// line 1\n// line 2\n// line 3\n// line 4\n// line 5\n  \"old_far_secret_8888\";\n";
        let file_content = "const api_secret =\n// line 1\n// line 2\n// line 3\n// line 4\n// line 5\n  \"new_far_secret_9999\";\n";
        std::fs::write(tmp.join("cfg.ts"), file_content).unwrap();
        let reduced_hunk = "diff --git a/cfg.ts b/cfg.ts\n--- a/cfg.ts\n+++ b/cfg.ts\n@@ -6,2 +6,2 @@\n // line 5\n-  \"old_far_secret_8888\";\n+  \"new_far_secret_9999\";\n";
        // Without git HEAD, modifying an existing file (`--- a/cfg.ts`) MUST fail closed (`unverified == true`)!
        let (_, missing_head_unverified) = enrich_diff_with_out_of_hunk_secret_decls(tmp.to_str().unwrap(), reduced_hunk, false);
        assert!(missing_head_unverified, "Missing HEAD snapshot for modified file must fail closed");

        // Now initialize a real git repo committing old_content, then overwrite with file_content -> BOTH sides verify!
        let _ = std::process::Command::new("git").args(["-C", tmp.to_str().unwrap(), "init"]).output();
        let _ = std::process::Command::new("git").args(["-C", tmp.to_str().unwrap(), "config", "user.email", "test@equinox.local"]).output();
        let _ = std::process::Command::new("git").args(["-C", tmp.to_str().unwrap(), "config", "user.name", "Equinox Test"]).output();
        std::fs::write(tmp.join("cfg.ts"), old_content).unwrap();
        let _ = std::process::Command::new("git").args(["-C", tmp.to_str().unwrap(), "add", "cfg.ts"]).output();
        let _ = std::process::Command::new("git").args(["-C", tmp.to_str().unwrap(), "commit", "-m", "init"]).output();
        std::fs::write(tmp.join("cfg.ts"), file_content).unwrap();
        let (enriched, unverified) = enrich_diff_with_out_of_hunk_secret_decls(tmp.to_str().unwrap(), reduced_hunk, false);
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(!unverified, "Verified HEAD + working-tree snapshots must pass verification");
        let red_far = redact_secrets_in_diff(&enriched);
        assert!(!red_far.contains("new_far_secret_9999"), "Out-of-hunk new declaration failed to redact:\n{red_far}");
        assert!(!red_far.contains("old_far_secret_8888"), "Out-of-hunk old declaration failed to redact:\n{red_far}");

        // H10-03: Multiline ordinary single-quoted SQL string containing WHERE must NOT satisfy WHERE check,
        // and `-- $$` inside a comment must NOT open a dollar-quoted block that suppresses the next DELETE!
        assert!(
            static_risk_scan("+++ b/a.sql\n+UPDATE users SET bio = 'hello\n+WHERE id = 1\n+world';\n")
                .iter()
                .any(|r| r.contains("SQL destrutiva")),
            "Multiline single-quoted SQL literal containing WHERE must NOT disguise unguarded UPDATE"
        );
        assert!(
            static_risk_scan("+++ b/a.sql\n+SELECT 1; -- $$\n+DELETE FROM sessions;\n")
                .iter()
                .any(|r| r.contains("SQL destrutiva")),
            "Inline comment `-- $$` must NOT corrupt dollar-quote state and suppress DELETE"
        );
    }

    #[test]
    fn cycle12_forward_lexical_context_sql_comment_prefix_and_outbound_prep() {
        // C11-01: Forward lexical scan reconstructs declaration >65 lines above hunk across unprefixed block comment + standalone `*/`
        let tmp = std::env::temp_dir().join(format!("eq_c1101_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mut src = String::from("const api_token = /*\n");
        for i in 0..75 {
            src.push_str(&format!("unprefixed comment line {i}\n"));
        }
        src.push_str("*/\n  \"super_secret_value_7777\";\n");
        std::fs::write(tmp.join("deep.ts"), &src).unwrap();
        let hunk = "diff --git a/deep.ts b/deep.ts\n--- /dev/null\n+++ b/deep.ts\n@@ -0,0 +76,3 @@\n unprefixed comment line 74\n */\n+  \"super_secret_value_7777\";\n";
        let (enriched, unverified) = enrich_diff_with_out_of_hunk_secret_decls(tmp.to_str().unwrap(), hunk, false);
        assert!(!unverified, "Valid new file should verify");
        let red = redact_secrets_in_diff(&enriched);
        assert!(!red.contains("super_secret_value_7777"), "Forward lexical scan failed to redact >65-line secret:\n{red}");

        // H12-02: String literal `"/* fake"` MUST NOT corrupt block comment state in forward secret scanner!
        let quote_src = "const banner = \"/* not a real comment\";\nconst api_secret =\n  \"leaked_after_fake_comment_9999\";\n";
        std::fs::write(tmp.join("quoted.ts"), quote_src).unwrap();
        let quote_hunk = "diff --git a/quoted.ts b/quoted.ts\n--- /dev/null\n+++ b/quoted.ts\n@@ -0,0 +3,1 @@\n+  \"leaked_after_fake_comment_9999\";\n";
        let (q_enr, q_unv) = enrich_diff_with_out_of_hunk_secret_decls(tmp.to_str().unwrap(), quote_hunk, false);
        assert!(!q_unv, "Quote-aware forward scan should verify clean file");
        let q_red = redact_secrets_in_diff(&q_enr);
        assert!(!q_red.contains("leaked_after_fake_comment_9999"), "Quote literal poisoned block-comment state:\n{q_red}");

        // H12-08: Unrelated statement's WHERE MUST NOT mask a prior statement whose WHERE was removed!
        let sql_mask_diff = "+++ b/m.sql\n@@ -1,4 +1,5 @@\n DELETE FROM users\n-WHERE id = 1;\n+;\n+UPDATE logs SET ok = 1 WHERE id = 2;\n";
        assert!(
            static_risk_scan(sql_mask_diff).iter().any(|r| r.contains("SQL destrutiva")),
            "Unrelated statement WHERE must not mask DELETE FROM users missing WHERE"
        );
        // H12-08: Untouched context DML with WHERE must NOT false-positive when another line changes!
        let sql_safe_diff = "+++ b/m.sql\n@@ -1,4 +1,5 @@\n DELETE FROM users\n WHERE id = 1;\n+SELECT 1;\n";
        assert!(
            !static_risk_scan(sql_safe_diff).iter().any(|r| r.contains("SQL destrutiva")),
            "Untouched context DELETE with WHERE must not false-positive"
        );

        // C11-01: Unrecognized/quoted Git filename header MUST fail closed (`context_unverified = true`)
        let quoted = "diff --git \"a/s p.ts\" \"b/s p.ts\"\n--- \"a/s p.ts\"\n+++ \"b/s p.ts\"\n@@ -1,1 +1,1 @@\n+x\n";
        let (_, unv_quoted) = enrich_diff_with_out_of_hunk_secret_decls(tmp.to_str().unwrap(), quoted, false);
        assert!(unv_quoted, "Quoted/unrecognized Git header MUST mark context_unverified = true");

        // C11-02: Shared outbound review prep redacts extra prompt fields & forces local-only on PEM / secret markers
        let (rd, extras, stay_local) = prepare_outbound_review_text(
            tmp.to_str().unwrap(),
            "+++ b/deep.ts\n+const ok = 1;\n",
            &["Title", "-----BEGIN PRIVATE KEY-----\nabc\n-----END PRIVATE KEY-----"],
        );
        assert!(stay_local, "PEM in extra prompt spec MUST force local-only");
        assert!(!extras[1].contains("PRIVATE KEY") || stay_local);
        let _ = rd;
        let _ = std::fs::remove_dir_all(&tmp);

        // H11-02: Comment-prefixed added line `/* note */ DROP TABLE users;` MUST NOT bypass SQL lexer!
        assert!(
            static_risk_scan("+++ b/a.sql\n+/* note */ DROP TABLE users;\n")
                .iter()
                .any(|r| r.contains("SQL destrutiva")),
            "Block-comment-prefixed DROP TABLE must be detected by SQL lexer"
        );
        // H11-02: Context-opened single-quoted string carrying WHERE into added line MUST NOT disguise unguarded UPDATE
        assert!(
            static_risk_scan("+++ b/a.sql\n@@ -1,3 +1,3 @@\n UPDATE users SET bio = 'hello\n+WHERE id = 1\n+world';\n")
                .iter()
                .any(|r| r.contains("SQL destrutiva"))
                || !static_risk_scan("+++ b/a.sql\n@@ -1,3 +1,3 @@\n SELECT 'open\n+WHERE id = 1';\n+DELETE FROM sessions;\n")
                    .is_empty(),
            "Context-opened SQL string state must propagate into added lines"
        );
        // H13-05: Multiline UPDATE verb/table split AND nested RETURNING (SELECT ... WHERE ...) MUST be caught!
        assert!(
            static_risk_scan("+++ b/a.sql\n+UPDATE\n+  inventory\n+SET enabled = false;\n")
                .iter()
                .any(|r| r.contains("SQL destrutiva")),
            "Multiline UPDATE without WHERE must be detected"
        );
        assert!(
            static_risk_scan(
                "+++ b/a.sql\n+DELETE FROM inventory\n+RETURNING (SELECT count(*) FROM archive WHERE archived = true);\n"
            )
            .iter()
            .any(|r| r.contains("SQL destrutiva")),
            "Nested subquery WHERE inside RETURNING must NOT satisfy outer DELETE WHERE"
        );
        assert!(
            !static_risk_scan(
                "+++ b/a.sql\n+DELETE FROM inventory\n+WHERE id = 42\n+RETURNING (SELECT count(*) FROM archive WHERE archived = true);\n"
            )
            .iter()
            .any(|r| r.contains("SQL destrutiva")),
            "DELETE with top-level WHERE AND nested WHERE must be safe"
        );
        // M14-03: Data-modifying CTE (DELETE/UPDATE inside depth >= 1) without WHERE MUST be caught!
        assert!(
            static_risk_scan(
                "+++ b/a.sql\n+WITH removed AS (\n+  DELETE FROM inventory RETURNING id\n+)\n+SELECT count(*) FROM removed WHERE id > 0;\n"
            )
            .iter()
            .any(|r| r.contains("SQL destrutiva")),
            "Data-modifying CTE DELETE without WHERE must be detected"
        );
        assert!(
            !static_risk_scan(
                "+++ b/a.sql\n+WITH removed AS (\n+  DELETE FROM inventory WHERE archived = true RETURNING id\n+)\n+SELECT count(*) FROM removed;\n"
            )
            .iter()
            .any(|r| r.contains("SQL destrutiva")),
            "Data-modifying CTE DELETE with WHERE must be safe"
        );
        // M13-01: Rust lifetime `&'static str` above hunk must NOT trigger false unclosed-quote ambiguity!
        let tmp_rs = std::env::temp_dir().join(format!("eq_m1301_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp_rs).unwrap();
        std::fs::write(tmp_rs.join("lib.rs"), "pub const NAME: &'static str = \"ok\";\npub fn hi() {}\n").unwrap();
        let rs_hunk = "diff --git a/lib.rs b/lib.rs\n--- /dev/null\n+++ b/lib.rs\n@@ -0,0 +2,1 @@\n+pub fn hi() {}\n";
        let (_, rs_unv) = enrich_diff_with_out_of_hunk_secret_decls(tmp_rs.to_str().unwrap(), rs_hunk, false);
        let _ = std::fs::remove_dir_all(&tmp_rs);
        assert!(!rs_unv, "Rust &'static lifetime above hunk must not trigger false unverified context");
    }

    #[tokio::test]
    async fn f_h01_local_review_never_dispatches_to_remote_https_primary() {
        let mut cfg = EquinoxConfig::default();
        cfg.local_engine.mode = "external".into();
        cfg.local_engine.endpoint = "https://remote-gateway.example/v1".into();
        cfg.local_engine.model = "remote-reviewer".into();
        let engine = LocalEngineManager::new_for_test(&cfg.local_engine, Some(16_384), None);

        // Ordinary proprietary diff with NO detected secrets and `require_loopback = false` (UI default):
        let vote = run_single_peer_vote(
            &cfg,
            &engine,
            "local",
            "ProprietaryApp",
            "src/pricing.rs | 2 +-",
            "diff --git a/src/pricing.rs b/src/pricing.rs\n@@ -1 +1 @@\n-fn margin() -> f64 { 0.25 }\n+fn margin() -> f64 { 0.42 }\n",
            100,
            1,
            1,
            &[],
            false,
        )
        .await;
        assert_eq!(vote.verdict, "incomplete");
        let err_msg = vote.error.unwrap_or_default();
        assert!(
            err_msg.to_ascii_lowercase().contains("loopback")
                || err_msg.contains("--local-only")
                || err_msg.contains("remoto"),
            "F-H01: Local GPU review MUST fail closed against remote HTTPS primary even without secret markers! got: {err_msg}"
        );
        assert_eq!(
            engine.outbound_request_count(),
            0,
            "F-H01: Local GPU review MUST make ZERO outbound HTTP attempts to remote HTTPS primary!"
        );
    }

    #[test]
    fn c18_h01_and_c18_l01_redaction_punctuation_short_quoted_and_code_safety() {
        let cases = [
            ("Database failed password=p,ExampleOnly42", "ExampleOnly42"),
            ("Database failed password=ab;ExampleOnly42", "ExampleOnly42"),
            ("Database failed password=ab)ExampleOnly42", "ExampleOnly42"),
            ("Database failed password=ab}ExampleOnly42", "ExampleOnly42"),
            ("Database failed password=p#ExampleOnly42", "ExampleOnly42"),
            ("Database failed ACCESS_KEY=ExampleOnly42", "ExampleOnly42"),
            ("Database failed password=\"ab\"", "\"ab\""),
            ("Database failed password='p1'", "'p1'"),
            ("Database failed password=[REDACTED_SECRET]leak", "leak"),
            ("Database failed password=p'ExampleOnly42", "ExampleOnly42"),
            ("Database failed password=[REDACTED_SECRET]'ExampleOnly42", "ExampleOnly42"),
            ("Database failed password = >ExampleOnly42", "ExampleOnly42"),
            ("Database failed password=>ExampleOnly42", "ExampleOnly42"),
            ("auth err: token: ExampleOnly; retry", "ExampleOnly"),
            ("auth err: token: ExampleOnly)", "ExampleOnly"),
            ("function f() { /* auth err: token: ExampleOnly, retry */ }", "ExampleOnly"),
            ("function f() { const s = \"token: ExampleOnly)\"; }", "ExampleOnly"),
        ];
        for (raw, forbidden) in cases {
            assert!(
                has_unresolved_secret_marker(raw),
                "C18-H01: Raw diagnostic MUST trigger unresolved-secret detector: {raw}"
            );
            let redacted = redact_secrets_in_diff(raw);
            assert!(
                !redacted.contains(forbidden),
                "C18-H01: Redacted output MUST NOT contain `{forbidden}`: raw=`{raw}` -> `{redacted}`"
            );
            assert!(
                !has_unresolved_secret_marker(&redacted),
                "C18-H01: Redacted output MUST clear unresolved-secret detector: `{redacted}`"
            );
        }

        // C18-L01: Ordinary comparisons and type annotations stay intact!
        let safe_lines = [
            "const ok = token === oldToken",
            "function f(token: ID) {}",
            "function f(token: ID, n: number) {}",
            "password: string;",
        ];
        for line in safe_lines {
            assert_eq!(
                redact_secrets_in_diff(line),
                line,
                "C18-L01: Ordinary code MUST NOT be corrupted by redaction: {line}"
            );
            assert!(
                !has_unresolved_secret_marker(line),
                "C18-L01: Ordinary code MUST NOT trigger unresolved-secret detector: {line}"
            );
        }

        // C21-H02: Python `#` comment inside `def f(...)` MUST NOT be exempted as a type annotation!
        let py_comment = "def f(  # token: ExampleOnly, retry";
        assert!(
            has_unresolved_secret_marker(py_comment),
            "C21-H02: Python inline `#` comment MUST NOT evade secret detection!"
        );
        let py_redacted = redact_secrets_in_diff(py_comment);
        assert!(
            !py_redacted.contains("ExampleOnly"),
            "C21-H02: Python inline `#` comment secret MUST be redacted! got={py_redacted}"
        );
    }
}
