use crate::config::EquinoxConfig;
use crate::db::Db;
use anyhow::Result;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::process::Command;
use std::sync::OnceLock;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterResult {
    pub category: String,
    pub filtered_output: String,
    pub raw_chars: usize,
    pub filtered_chars: usize,
    pub est_raw_tokens: i64,
    pub est_filtered_tokens: i64,
    pub tokens_saved: i64,
    pub reduction_pct: f64,
    pub full_log_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterExecution {
    pub command: String,
    pub exit_code: i32,
    pub result: FilterResult,
}

fn ansi_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07]*\x07").unwrap())
}

pub fn strip_ansi(input: &str) -> String {
    ansi_re().replace_all(input, "").into_owned()
}

/// Safe allowlist for transparent `PreToolUse` command wrapping (RTK pattern):
/// only wraps read-only / test / build / git status commands with no shell chaining or redirects.
pub fn should_auto_wrap_command(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty() || trimmed.len() > 600 {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("equinox") && lower.contains("filter") {
        return false;
    }
    // Never wrap chained commands, pipes, redirections, subshells, or interactive editors
    for forbidden in ["|", ">", "<", "&&", "||", ";", "$(", "`", "\n", "<<"] {
        if trimmed.contains(forbidden) {
            return false;
        }
    }
    let prefixes = [
        "git status",
        "git diff",
        "git log",
        "cargo test",
        "cargo check",
        "cargo build",
        "cargo clippy",
        "npx vitest",
        "vitest ",
        "npx jest",
        "jest ",
        "npm test",
        "npm run test",
        "npm run build",
        "pnpm test",
        "pytest",
        "go test",
        "docker ps",
        "docker logs",
        "npx tsc",
        "tsc ",
        "eslint ",
    ];
    prefixes.iter().any(|p| lower.starts_with(p) || lower == p.trim())
}

pub fn filter_output(command: &str, stdout: &str, stderr: &str, exit_code: i32) -> FilterResult {
    let combined_raw = if stderr.trim().is_empty() {
        stdout.to_string()
    } else if stdout.trim().is_empty() {
        stderr.to_string()
    } else {
        format!("{stdout}\n{stderr}")
    };
    let clean = strip_ansi(&combined_raw).replace('\r', "");
    let raw_chars = combined_raw.len();
    let cmd_lower = command.trim().to_ascii_lowercase();

    let (category, mut filtered) = if cmd_lower.starts_with("git status") {
        ("git_status", filter_git_status(&clean))
    } else if cmd_lower.starts_with("git diff") {
        ("git_diff", filter_git_diff(&clean))
    } else if cmd_lower.starts_with("git log") {
        ("git_log", filter_generic(&clean, 40, exit_code))
    } else if cmd_lower.contains("vitest")
        || cmd_lower.contains("jest")
        || cmd_lower.contains("npm test")
        || cmd_lower.contains("pnpm test")
        || cmd_lower.contains("pytest")
        || cmd_lower.contains("go test")
    {
        ("test_runner", filter_test_runner(&clean, exit_code))
    } else if cmd_lower.starts_with("cargo ") {
        ("cargo", filter_cargo(&clean, exit_code))
    } else if cmd_lower.contains("tsc") || cmd_lower.contains("eslint") {
        ("lint_typecheck", filter_generic(&clean, 60, exit_code))
    } else {
        ("generic", filter_generic(&clean, 55, exit_code))
    };

    let mut full_log_path = None;
    if exit_code != 0 && raw_chars > 2200 && filtered.len() + 400 < raw_chars {
        let dir = EquinoxConfig::home_dir().join("filter_logs");
        if std::fs::create_dir_all(&dir).is_ok() {
            let file = dir.join(format!("cmd_{}.log", &Uuid::new_v4().simple().to_string()[..10]));
            if std::fs::write(&file, &clean).is_ok() {
                let p = file.to_string_lossy().replace('\\', "/");
                filtered.push_str(&format!("\n[equinox-filter: full raw error log -> {p}]"));
                full_log_path = Some(p);
            }
        }
    }

    // Never make output longer than raw input
    if filtered.len() > clean.len() {
        filtered = clean;
    }

    let filtered_chars = filtered.len();
    let est_raw_tokens = (raw_chars as i64 / 4).max(1);
    let est_filtered_tokens = (filtered_chars as i64 / 4).max(1);
    let tokens_saved = est_raw_tokens.saturating_sub(est_filtered_tokens);
    let reduction_pct = if raw_chars > 0 {
        (((raw_chars.saturating_sub(filtered_chars)) as f64 / raw_chars as f64) * 100.0 * 10.0)
            .round()
            / 10.0
    } else {
        0.0
    };

    FilterResult {
        category: category.to_string(),
        filtered_output: filtered,
        raw_chars,
        filtered_chars,
        est_raw_tokens,
        est_filtered_tokens,
        tokens_saved,
        reduction_pct,
        full_log_path,
    }
}

fn filter_git_status(text: &str) -> String {
    let mut branch = String::new();
    let mut staged = Vec::new();
    let mut modified = Vec::new();
    let mut untracked = Vec::new();
    let mut section = "";

    for raw in text.lines() {
        let l = raw.trim();
        if l.is_empty() || l.starts_with("(use \"git") || l.starts_with("no changes added") {
            continue;
        }
        if l.starts_with("On branch ") || l.starts_with("HEAD detached") || l.starts_with("## ") {
            branch = l.to_string();
            continue;
        }
        if l.starts_with("Changes to be committed:") {
            section = "staged";
            continue;
        }
        if l.starts_with("Changes not staged") {
            section = "modified";
            continue;
        }
        if l.starts_with("Untracked files:") {
            section = "untracked";
            continue;
        }
        // Short porcelain format (`M  foo`, `?? bar`)
        if raw.len() >= 3 && matches!(raw.as_bytes()[0], b'M' | b'A' | b'D' | b'R' | b'?' | b' ') && matches!(raw.as_bytes()[1], b'M' | b'A' | b'D' | b'R' | b'?' | b' ') && raw.as_bytes()[2] == b' ' {
            if raw.starts_with("??") {
                untracked.push(raw[3..].trim().to_string());
            } else if raw.as_bytes()[0] != b' ' {
                staged.push(l.to_string());
            } else {
                modified.push(l.to_string());
            }
            continue;
        }
        match section {
            "staged" => staged.push(l.to_string()),
            "modified" => modified.push(l.to_string()),
            "untracked" => untracked.push(l.to_string()),
            _ => {}
        }
    }

    if branch.is_empty() && staged.is_empty() && modified.is_empty() && untracked.is_empty() {
        return text.trim().to_string();
    }

    let mut out = Vec::new();
    if !branch.is_empty() {
        out.push(branch);
    }
    if !staged.is_empty() {
        out.push(format!("Staged ({}): {}", staged.len(), staged.iter().take(20).cloned().collect::<Vec<_>>().join(", ")));
    }
    if !modified.is_empty() {
        out.push(format!("Modified ({}): {}", modified.len(), modified.iter().take(25).cloned().collect::<Vec<_>>().join(", ")));
    }
    if !untracked.is_empty() {
        let extra = if untracked.len() > 15 { format!(" (+{} more)", untracked.len() - 15) } else { String::new() };
        out.push(format!("Untracked ({}): {}{extra}", untracked.len(), untracked.iter().take(15).cloned().collect::<Vec<_>>().join(", ")));
    }
    if staged.is_empty() && modified.is_empty() && untracked.is_empty() {
        out.push("Working tree clean.".to_string());
    }
    out.join("\n")
}

fn filter_git_diff(text: &str) -> String {
    let mut kept = Vec::new();
    let mut skipped_ctx = 0usize;
    for l in text.lines() {
        if l.starts_with("diff --git")
            || l.starts_with("@@ ")
            || l.starts_with("+++")
            || l.starts_with("---")
            || l.starts_with('+')
            || l.starts_with('-')
        {
            if skipped_ctx > 0 {
                kept.push(format!("  ... ({skipped_ctx} unchanged context lines omitted)"));
                skipped_ctx = 0;
            }
            kept.push(l.to_string());
        } else if l.starts_with("index ") || l.starts_with("new file mode") || l.starts_with("deleted file mode") {
            continue;
        } else {
            skipped_ctx += 1;
        }
        if kept.len() >= 220 {
            kept.push("... [diff truncated by equinox-filter — inspect specific file for full hunk]".to_string());
            break;
        }
    }
    kept.join("\n")
}

fn filter_test_runner(text: &str, exit_code: i32) -> String {
    let mut summary = Vec::new();
    let mut failures = Vec::new();
    let mut in_fail_block = false;
    let mut passed_omitted = 0usize;

    for raw in text.lines() {
        let l = raw.trim_end();
        let t = l.trim();
        if t.is_empty() {
            if in_fail_block && failures.len() < 140 {
                failures.push(String::new());
            }
            continue;
        }
        // Strip verbose passing lines & progress noise
        if t.starts_with('✓')
            || t.starts_with("PASS ")
            || t.starts_with("ok ")
            || (t.contains(" ... ok") && !t.contains("FAILED"))
            || t.starts_with("RUN  v")
            || t.starts_with("stdout |")
        {
            passed_omitted += 1;
            in_fail_block = false;
            continue;
        }
        if t.starts_with("Test Files")
            || t.starts_with("Tests ")
            || t.starts_with("Start at")
            || t.starts_with("Duration")
            || t.starts_with("Test Suites:")
            || t.starts_with("test result:")
            || t.contains("passed") && (t.contains("failed") || t.contains("skipped") || t.contains("in "))
        {
            summary.push(t.to_string());
            in_fail_block = false;
            continue;
        }
        if t.starts_with("FAIL ")
            || t.starts_with('×')
            || t.starts_with("AssertionError")
            || t.starts_with("Error:")
            || t.starts_with("Expected:")
            || t.starts_with("Received:")
            || t.contains("FAILED")
            || t.contains("panicked at")
            || t.starts_with("❯")
        {
            in_fail_block = true;
            if failures.len() < 140 {
                failures.push(l.to_string());
            }
            continue;
        }
        if in_fail_block && failures.len() < 140 {
            // Drop deep node_modules frames while keeping user code frames
            if t.starts_with("at ") && t.contains("node_modules") {
                continue;
            }
            failures.push(l.to_string());
        }
    }

    let mut out = Vec::new();
    if exit_code == 0 {
        if !summary.is_empty() {
            out.extend(summary);
        } else {
            out.push(format!("Tests passed ({passed_omitted} passing lines compacted)."));
        }
        if passed_omitted > 0 {
            out.push(format!("[equinox-filter: {passed_omitted} verbose passing lines omitted]"));
        }
    } else {
        if !failures.is_empty() {
            out.extend(failures);
        } else {
            out.push(filter_generic(text, 70, exit_code));
        }
        if !summary.is_empty() {
            out.push("--- Summary ---".to_string());
            out.extend(summary);
        }
    }
    out.join("\n")
}

fn filter_cargo(text: &str, exit_code: i32) -> String {
    let mut kept = Vec::new();
    let mut compiled_count = 0usize;
    let mut ok_tests = 0usize;
    let mut keep_diag = false;

    for raw in text.lines() {
        let l = raw.trim_end();
        let t = l.trim();
        if t.starts_with("Compiling ")
            || t.starts_with("Checking ")
            || t.starts_with("Downloading ")
            || t.starts_with("Downloaded ")
            || t.starts_with("Fresh ")
            || t.starts_with("Blocking waiting for file lock")
        {
            compiled_count += 1;
            keep_diag = false;
            continue;
        }
        if t.starts_with("test ") && t.ends_with("... ok") {
            ok_tests += 1;
            keep_diag = false;
            continue;
        }
        if t.starts_with("error")
            || t.starts_with("warning:")
            || t.starts_with("failures:")
            || t.starts_with("test result:")
            || t.starts_with("Finished ")
            || t.contains("... FAILED")
            || t.contains("panicked at")
        {
            keep_diag = true;
            kept.push(l.to_string());
            continue;
        }
        if keep_diag && kept.len() < 160 {
            kept.push(l.to_string());
        }
    }

    if compiled_count > 0 {
        kept.insert(0, format!("[equinox-filter: {compiled_count} Compiling/Checking lines omitted]"));
    }
    if ok_tests > 0 && exit_code == 0 {
        kept.push(format!("[equinox-filter: {ok_tests} passing unit tests omitted]"));
    }
    if kept.is_empty() {
        return filter_generic(text, 50, exit_code);
    }
    kept.join("\n")
}

fn filter_generic(text: &str, max_lines: usize, exit_code: i32) -> String {
    let mut lines = Vec::new();
    let mut seen_dups = HashSet::new();
    let mut dup_count = 0usize;

    for raw in text.lines() {
        let l = raw.trim_end();
        let t = l.trim();
        if t.is_empty() {
            continue;
        }
        // Collapse repeated noisy log lines while preserving errors
        let is_error = t.to_ascii_lowercase().contains("error")
            || t.to_ascii_lowercase().contains("fail")
            || t.to_ascii_lowercase().contains("warn")
            || t.to_ascii_lowercase().contains("panic");
        if !is_error && !seen_dups.insert(t.to_string()) {
            dup_count += 1;
            continue;
        }
        lines.push(l.to_string());
    }

    if lines.len() <= max_lines {
        if dup_count > 3 {
            lines.push(format!("[equinox-filter: {dup_count} duplicate lines collapsed]"));
        }
        return lines.join("\n");
    }

    let head = if exit_code != 0 { max_lines / 3 } else { max_lines / 2 };
    let tail = max_lines - head;
    let omitted = lines.len().saturating_sub(head + tail);
    let mut out = Vec::with_capacity(max_lines + 2);
    out.extend(lines[..head].iter().cloned());
    out.push(format!("... [equinox-filter: {omitted} middle lines omitted, {dup_count} duplicates collapsed] ..."));
    out.extend(lines[lines.len() - tail..].iter().cloned());
    out.join("\n")
}

pub fn run_filtered_command(
    command: &str,
    cwd: Option<&str>,
    provider: &str,
    db: Option<&Db>,
) -> Result<FilterExecution> {
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", command]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-lc", command]);
        c
    };
    if let Some(dir) = cwd.filter(|s| !s.trim().is_empty()) {
        cmd.current_dir(dir);
    }
    let output = cmd.output()?;
    let exit_code = output.status.code().unwrap_or(1);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let result = filter_output(command, &stdout, &stderr, exit_code);

    if let Some(db) = db {
        if result.tokens_saved > 15 {
            let short_cmd: String = command.chars().take(72).collect();
            let _ = db.log_event(
                "cli_filter",
                provider,
                &format!("Filtro RTK ({}) poupou {} tok", result.category, result.tokens_saved),
                &format!("{short_cmd} (-{:.0}%)", result.reduction_pct),
                0,
                result.tokens_saved,
            );
        }
    }

    Ok(FilterExecution {
        command: command.to_string(),
        exit_code,
        result,
    })
}

pub fn run_filter_cli(provider: &str, args: &[String]) -> i32 {
    if args.is_empty() {
        eprintln!("Usage: equinox filter [--provider claude] -- <command...>");
        return 2;
    }
    let command = args.join(" ");
    let db = Db::open(&EquinoxConfig::db_path()).ok();
    match run_filtered_command(&command, None, provider, db.as_ref()) {
        Ok(exec) => {
            if !exec.result.filtered_output.is_empty() {
                println!("{}", exec.result.filtered_output);
            }
            exec.exit_code
        }
        Err(e) => {
            eprintln!("equinox filter failed: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_noisy_cargo_and_vitest_while_preserving_failures() {
        let mut noisy_cargo = String::new();
        for i in 0..80 {
            noisy_cargo.push_str(&format!("   Compiling dep_{i} v0.1.0\n"));
        }
        noisy_cargo.push_str("error[E0308]: mismatched types\n  --> src/main.rs:42:10\n   | expected usize, found &str\n");
        let res = filter_output("cargo check", &noisy_cargo, "", 101);
        assert!(res.filtered_output.contains("error[E0308]"));
        assert!(res.filtered_output.contains("src/main.rs:42:10"));
        assert!(res.reduction_pct > 70.0, "expected >70% reduction, got {}", res.reduction_pct);

        let mut noisy_vitest = String::new();
        for i in 0..60 {
            noisy_vitest.push_str(&format!(" ✓ src/test_{i}.spec.ts (4 tests) 12ms\n"));
        }
        noisy_vitest.push_str(" FAIL  src/billing.spec.ts > calculates tax\nAssertionError: expected 10 to equal 12\n    at src/billing.spec.ts:19:5\n    at node_modules/vitest/dist/runner.js:99:1\nTest Files  1 failed | 60 passed (61)\n");
        let vres = filter_output("npx vitest run", &noisy_vitest, "", 1);
        assert!(vres.filtered_output.contains("AssertionError: expected 10 to equal 12"));
        assert!(!vres.filtered_output.contains("node_modules/vitest"));
        assert!(vres.filtered_output.contains("Test Files  1 failed"));
        assert!(vres.reduction_pct > 70.0);

        assert!(should_auto_wrap_command("cargo test --lib"));
        assert!(should_auto_wrap_command("git status"));
        assert!(!should_auto_wrap_command("git status | head -n 5"));
        assert!(!should_auto_wrap_command("cat << 'EOF' > foo.ts\nx\nEOF"));
    }
}
