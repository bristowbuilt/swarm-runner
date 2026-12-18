//! Pure parsing helpers for [`crate::baseline::FailureSignature`]: structured jig reports,
//! test-runner failure parsers (Rust libtest normal & `--quiet`, `cargo-nextest`, `pytest`,
//! `go test`, Swift `XCTest`, Jest/Vitest), truncation detection, and non-test residual lines.

use std::collections::BTreeSet;

/// Opening sentinel for a structured failure report emitted at the end of a built-in jig.
pub const STRUCTURED_REPORT_BEGIN: &str = "__SWARM_CHECK_REPORT_BEGIN__";
/// Closing sentinel for a structured failure report emitted at the end of a built-in jig.
pub const STRUCTURED_REPORT_END: &str = "__SWARM_CHECK_REPORT_END__";
/// Maximum non-test output lines kept in a [`crate::baseline::FailureSignature`]. Exceeding
/// this marks the signature `truncated = true` so comparison fails closed as `New`.
pub(crate) const MAX_SIGNATURE_LINES: usize = 200;

/// Parsed failure details from one command or jig output.
#[derive(Debug, Default)]
pub(crate) struct ParsedOutput {
    pub stages: BTreeSet<String>,
    pub tests: BTreeSet<String>,
    pub lines: BTreeSet<String>,
    pub truncated: bool,
}

/// Removes a trailing structured report block from `output` for human-facing excerpts.
pub fn strip_structured_report(output: &str) -> String {
    let trimmed = output.trim_end();
    let Some(end_stripped) = trimmed.strip_suffix(STRUCTURED_REPORT_END) else {
        return output.to_owned();
    };
    let Some(begin_idx) = end_stripped.rfind(STRUCTURED_REPORT_BEGIN) else {
        return output.to_owned();
    };
    let prefix = &end_stripped[..begin_idx];
    prefix.trim_end().to_owned()
}

/// Returns `true` if `output` contains known capture/excerpt truncation markers.
pub(crate) fn has_truncation_marker(output: &str) -> bool {
    output.lines().any(|raw| {
        let line = raw.trim();
        (line.starts_with("[... ") && line.ends_with(" bytes elided ...]"))
            || line.ends_with("[truncated]")
    })
}

/// Parses one command's output (preferring a trailing structured jig report when present).
pub(crate) fn parse_command_output(label: &str, output: &str, truncated: bool) -> ParsedOutput {
    let mut out = ParsedOutput {
        truncated: truncated || has_truncation_marker(output),
        ..ParsedOutput::default()
    };
    if let Some(body) = trailing_structured_report(output) {
        parse_structured_body(label, body, &mut out);
        return out;
    }
    parse_unstructured(label, output, &mut out);
    out
}

/// Extracts the body of a trailing structured report block (only when it ends the output,
/// preventing untrusted test stdout from spoofing an earlier report block).
fn trailing_structured_report(output: &str) -> Option<&str> {
    let trimmed = output.trim_end();
    let before_end = trimmed.strip_suffix(STRUCTURED_REPORT_END)?;
    let before_end = before_end.strip_suffix('\n').unwrap_or(before_end);
    let begin_idx = before_end.rfind(STRUCTURED_REPORT_BEGIN)?;
    if begin_idx > 0 && before_end.as_bytes()[begin_idx - 1] != b'\n' {
        return None;
    }
    let after_begin = &before_end[begin_idx + STRUCTURED_REPORT_BEGIN.len()..];
    if !after_begin.is_empty() && !after_begin.starts_with('\n') {
        return None;
    }
    Some(after_begin.trim_start_matches('\n'))
}

fn parse_structured_body(label: &str, body: &str, out: &mut ParsedOutput) {
    let mut saw_any = false;
    for raw in body.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(stage) = line.strip_prefix("stage:") {
            let stage = stage.trim();
            if !stage.is_empty() {
                out.stages.insert(stage.to_owned());
                saw_any = true;
            }
        } else if let Some(test) = line.strip_prefix("test:") {
            let test = test.trim();
            if !test.is_empty() {
                out.tests.insert(test.to_owned());
                saw_any = true;
            }
        } else if let Some(detail) = line.strip_prefix("detail:") {
            let detail = detail.trim();
            if !detail.is_empty() {
                push_bounded_line(&mut out.lines, &mut out.truncated, scoped(label, detail));
                saw_any = true;
            }
        } else if line == "truncated:1" {
            out.truncated = true;
            saw_any = true;
        }
    }
    if !saw_any {
        out.truncated = true;
    }
}

fn parse_unstructured(label: &str, output: &str, out: &mut ParsedOutput) {
    let (tests, extracted_count, libtest_reported_failed, nextest_reported_failed, bad_summary) =
        extract_tests_and_counts(output);
    out.tests = tests;
    if bad_summary
        || (libtest_reported_failed > 0 && extracted_count < libtest_reported_failed)
        || (nextest_reported_failed > 0 && out.tests.len() < nextest_reported_failed)
    {
        let stage = if label.is_empty() {
            "unparsed_test_failure".to_owned()
        } else {
            format!("{label}:unparsed_test_failure")
        };
        out.stages.insert(stage);
    }
    if out.tests.is_empty() {
        for raw in output.lines() {
            let line = raw.trim();
            if line.is_empty() || is_section_header(line) {
                continue;
            }
            push_bounded_line(&mut out.lines, &mut out.truncated, scoped(label, line));
        }
        return;
    }
    // Even when failing test names were parsed, keep every non-boilerplate line (such as a
    // compiler error in another crate or a custom linter failure in the same script) so
    // non-test errors are never excused alongside a known failing test.
    let mut in_test_stdout = false;
    let mut in_target_failed_list = false;
    for raw in output.lines() {
        let line = raw.trim();
        if line.is_empty() || is_section_header(line) {
            in_target_failed_list = false;
            continue;
        }
        if let Some(rest) = line.strip_prefix("---- ")
            && let Some(name) = rest.strip_suffix(" stdout ----")
        {
            in_test_stdout = out.tests.contains(name.trim());
            continue;
        }
        if line == "failures:" || line.starts_with("test result:") {
            in_test_stdout = false;
            continue;
        }
        if in_test_stdout {
            continue;
        }
        if is_cargo_target_failed_header(line) {
            in_target_failed_list = true;
            continue;
        }
        if in_target_failed_list && raw.starts_with("    ") && line.starts_with('`') {
            continue;
        }
        in_target_failed_list = false;
        if is_benign_test_line(raw, line, &out.tests) {
            continue;
        }
        push_bounded_line(&mut out.lines, &mut out.truncated, scoped(label, line));
    }
}

fn push_bounded_line(lines: &mut BTreeSet<String>, truncated: &mut bool, entry: String) {
    if lines.contains(&entry) {
        return;
    }
    if lines.len() >= MAX_SIGNATURE_LINES {
        *truncated = true;
        return;
    }
    lines.insert(entry);
}

fn scoped(label: &str, line: &str) -> String {
    if label.is_empty() {
        line.to_owned()
    } else {
        format!("[{label}] {line}")
    }
}

fn is_section_header(line: &str) -> bool {
    line.starts_with("== ") && line.ends_with(" ==")
}

fn is_cargo_target_failed_header(line: &str) -> bool {
    line.starts_with("error: ")
        && (line.contains(" target failed:") || line.contains(" targets failed:"))
}

/// Extracts failing test names and runner-reported failure counts from standard test output.
fn extract_tests_and_counts(output: &str) -> (BTreeSet<String>, usize, usize, usize, bool) {
    let mut tests = BTreeSet::new();
    let mut extracted_libtest_count = 0usize;
    let mut libtest_reported_failed = 0usize;
    let mut nextest_reported_failed = 0usize;
    let mut bad_summary = false;
    let mut in_failures_list = false;

    for raw in output.lines() {
        let line = raw.trim();
        if in_failures_list {
            if raw.starts_with("    ") && !line.is_empty() && !line.starts_with("---- ") {
                tests.insert(line.to_owned());
                extracted_libtest_count = extracted_libtest_count.saturating_add(1);
                continue;
            }
            in_failures_list = false;
        }
        if line == "failures:" {
            in_failures_list = true;
            continue;
        }
        if let Some(n) = parse_libtest_failed_count(line) {
            libtest_reported_failed = libtest_reported_failed.saturating_add(n);
            continue;
        }
        if let Some((n, non_fail_issue)) = parse_nextest_summary(line) {
            nextest_reported_failed = nextest_reported_failed.saturating_add(n);
            bad_summary |= non_fail_issue;
            continue;
        }
        if let Some(name) = parse_single_test_failure(line) {
            tests.insert(name);
        }
    }
    let count = extracted_libtest_count.max(tests.len());
    (
        tests,
        count,
        libtest_reported_failed,
        nextest_reported_failed,
        bad_summary,
    )
}

fn parse_single_test_failure(line: &str) -> Option<String> {
    // Rust `cargo test` / libtest normal: `test module::name ... FAILED`
    if let Some(rest) = line.strip_prefix("test ")
        && let Some(name) = rest.strip_suffix(" ... FAILED")
    {
        let name = name.trim();
        if !name.is_empty() {
            return Some(name.to_owned());
        }
    }
    // Rust `cargo test --quiet` (Rust 1.88+): `module::name --- FAILED`
    if let Some(name) = line.strip_suffix(" --- FAILED") {
        let name = name.trim();
        if !name.is_empty() && !name.contains(' ') {
            return Some(name.to_owned());
        }
    }
    // Rust `cargo nextest`: `FAIL [   0.006s] (2/2) pkg tests::name` or `FAIL [   0.006s] pkg name`
    if let Some(name) = parse_nextest_fail_line(line) {
        return Some(name);
    }
    // pytest: `FAILED path/to/test.py::test_name` (optionally followed by ` - reason`)
    if let Some(rest) = line.strip_prefix("FAILED ") {
        let node = rest.split(" - ").next().unwrap_or(rest).trim();
        if !node.is_empty() && !node.starts_with('(') {
            return Some(node.to_owned());
        }
    }
    // Go: `--- FAIL: TestName (0.00s)`
    if let Some(rest) = line.strip_prefix("--- FAIL: ") {
        let name = rest.split_whitespace().next().unwrap_or("").trim();
        if !name.is_empty() {
            return Some(name.to_owned());
        }
    }
    // Swift XCTest: `Test Case '-[Suite testName]' failed (0.01 seconds).`
    if let Some(rest) = line.strip_prefix("Test Case '")
        && let Some((name, after)) = rest.split_once("' ")
        && after.starts_with("failed")
    {
        let name = name.trim();
        if !name.is_empty() {
            return Some(name.to_owned());
        }
    }
    // Jest / Vitest: `× test name` / `✕ test name` / `FAIL: ` / `FAILED: `
    for prefix in ["× ", "✕ ", "FAIL: ", "FAILED: "] {
        if let Some(rest) = line.strip_prefix(prefix) {
            let name = rest.trim();
            if !name.is_empty() {
                return Some(name.to_owned());
            }
        }
    }
    None
}

fn parse_nextest_fail_line(line: &str) -> Option<String> {
    let rest = line.strip_prefix("FAIL [")?;
    let (_, after_bracket) = rest.split_once(']')?;
    let mut body = after_bracket.trim();
    if let Some(paren) = body.strip_prefix('(')
        && let Some((_, after_paren)) = paren.split_once(')')
    {
        body = after_paren.trim();
    }
    (!body.is_empty()).then(|| body.to_owned())
}

fn parse_libtest_failed_count(line: &str) -> Option<usize> {
    let rest = line.strip_prefix("test result: FAILED.")?;
    for part in rest.split(';') {
        let trimmed = part.trim();
        if let Some(num) = trimmed.strip_suffix(" failed") {
            return num.trim().parse::<usize>().ok();
        }
    }
    None
}

fn parse_nextest_summary(line: &str) -> Option<(usize, bool)> {
    let rest = line.strip_prefix("Summary [")?;
    let (_, after) = rest.split_once(']')?;
    let mut failed = 0usize;
    let mut non_fail_issue = false;
    for part in after.split([',', ':']) {
        let trimmed = part.trim();
        if let Some(num) = trimmed.strip_suffix(" failed")
            && let Ok(n) = num.trim().parse::<usize>()
        {
            failed = failed.saturating_add(n);
        }
        for bad in ["timed out", "execfail", "aborted"] {
            if trimmed.ends_with(bad) {
                non_fail_issue = true;
            }
        }
    }
    Some((failed, non_fail_issue))
}

/// Returns `true` only for recognized benign test-runner progress, passing, or already-parsed
/// failing test lines. Anything unrecognized (compile errors, custom linters, extra failures)
/// returns `false` and is kept in `output_lines`.
fn is_benign_test_line(raw: &str, line: &str, known_tests: &BTreeSet<String>) -> bool {
    if parse_single_test_failure(line).is_some() {
        return true;
    }
    if raw.starts_with("    ") && known_tests.contains(line) {
        return true;
    }
    if line.starts_with("running ") && (line.ends_with(" test") || line.ends_with(" tests")) {
        return true;
    }
    if line.starts_with("test ") && (line.ends_with(" ... ok") || line.ends_with(" ... ignored")) {
        return true;
    }
    if line.starts_with("test result: ok.") || line.starts_with("test result: FAILED.") {
        return true;
    }
    if is_quiet_dot_line(line) {
        return true;
    }
    for prefix in [
        "Compiling ",
        "Checking ",
        "Finished ",
        "Blocking ",
        "Running ",
        "Doc-tests ",
        "Nextest run ID ",
        "Starting ",
        "PASS [",
        "SKIP [",
        "Summary [",
        "error: test failed, to rerun pass",
        "=== RUN ",
        "--- PASS: ",
        "ok  \t",
        "Test Suite '",
        "Executed ",
    ] {
        if line.starts_with(prefix) {
            return true;
        }
    }
    if matches!(
        line,
        "error: test run failed" | "PASS" | "FAIL" | "short test summary info"
    ) {
        return true;
    }
    if line.chars().all(|c| c == '─' || c == '=') {
        return true;
    }
    if line.starts_with("Test Case '") && !line.contains("' failed") {
        return true;
    }
    false
}

fn is_quiet_dot_line(line: &str) -> bool {
    let mut parts = line.split_whitespace();
    let Some(first) = parts.next() else {
        return false;
    };
    if !first.chars().all(|c| matches!(c, '.' | 'i' | 'F')) {
        return false;
    }
    match parts.next() {
        None => true,
        Some(ratio) if parts.next().is_none() => ratio.split_once('/').is_some_and(|(a, b)| {
            !a.is_empty()
                && !b.is_empty()
                && a.chars().all(|c| c.is_ascii_digit())
                && b.chars().all(|c| c.is_ascii_digit())
        }),
        Some(_) => false,
    }
}

/// Parses failing command/jig labels from the check runner's structured summary:
/// e.g. `"full check: rust: failed (exit 1); checks: `cmd a`: failed (exit 2)"`.
pub(crate) fn extract_failed_commands(summary: &str) -> Vec<String> {
    let mut out = BTreeSet::new();
    for raw_part in summary.split(';') {
        let mut part = raw_part.trim();
        for prefix in [
            "full check:",
            "fast check:",
            "full checks:",
            "fast checks:",
            "checks:",
        ] {
            if let Some(rest) = part.strip_prefix(prefix) {
                part = rest.trim();
            }
        }
        if let Some((label, rest)) = part.rsplit_once(": ") {
            let status = rest.trim();
            if status.starts_with("failed")
                || status.starts_with("missing tool")
                || status.starts_with("environment failure")
            {
                let clean = label.trim().trim_matches('`').trim();
                if !clean.is_empty() {
                    out.insert(clean.to_owned());
                }
            }
        }
    }
    out.into_iter().collect()
}
