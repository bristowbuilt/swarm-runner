//! Pure parsing helpers for [`crate::baseline::FailureSignature`]: authenticated out-of-band
//! structured jig reports, residual line filtering, truncation detection, and summary command
//! extraction.

use std::collections::BTreeSet;

use crate::baseline_runners::{
    extract_tests_and_counts, is_volatile_summary_line, parse_cargo_rerun_target,
    parse_pytest_fail_line, parse_single_test_failure,
};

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
    pub unparsed: bool,
}

/// Returns `true` if `output` contains known capture/excerpt truncation markers.
pub(crate) fn has_truncation_marker(output: &str) -> bool {
    output.lines().any(|raw| {
        let line = raw.trim();
        (line.starts_with("[... ") && line.ends_with(" bytes elided ...]"))
            || line.ends_with("[truncated]")
    })
}

/// Parses one command's output. Only an out-of-band `structured_report` authenticated by the
/// check runner for a built-in jig is treated as structured; raw command output is always
/// parsed through the unstructured, fail-closed path.
pub(crate) fn parse_command_output(
    label: &str,
    output: &str,
    truncated: bool,
    structured_report: Option<&str>,
) -> ParsedOutput {
    let mut out = ParsedOutput {
        truncated: truncated || has_truncation_marker(output),
        ..ParsedOutput::default()
    };
    if let Some(body) = structured_report {
        parse_structured_body(label, body, &mut out);
        return out;
    }
    parse_unstructured(label, output, &mut out);
    out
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
                if is_unparsed_stage(stage) {
                    out.unparsed = true;
                }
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
            if !detail.is_empty() && !is_volatile_summary_line(detail) {
                push_bounded_line(&mut out.lines, &mut out.truncated, scoped(label, detail));
                saw_any = true;
            }
        } else if line == "unparsed:1" {
            out.unparsed = true;
            saw_any = true;
        } else if line == "truncated:1" {
            out.truncated = true;
            saw_any = true;
        }
    }
    if !saw_any {
        out.unparsed = true;
    }
}

fn is_unparsed_stage(stage: &str) -> bool {
    stage == "unparsed_test_failure"
        || stage.ends_with(":unparsed_test_failure")
        || stage.ends_with(":test_unparsed")
}

fn parse_unstructured(label: &str, output: &str, out: &mut ParsedOutput) {
    let extracted = extract_tests_and_counts(output);
    out.tests = extracted.tests;
    if extracted.unparsed {
        out.unparsed = true;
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
            if line.is_empty() || is_section_header(line) || is_volatile_summary_line(line) {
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
            in_test_stdout = matches_known_test(name.trim(), &out.tests);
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

fn matches_known_test(bare: &str, known: &BTreeSet<String>) -> bool {
    known.contains(bare)
        || known
            .iter()
            .any(|k| k.ends_with(&format!("::{bare}")) || k.ends_with(&format!(" {bare}")))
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

/// Returns `true` only for recognized benign test-runner progress, passing, volatile summary,
/// or already-parsed failing test lines.
fn is_benign_test_line(raw: &str, line: &str, known_tests: &BTreeSet<String>) -> bool {
    if is_volatile_summary_line(line)
        || parse_pytest_fail_line(line).is_some()
        || parse_single_test_failure(line).is_some()
        || parse_cargo_rerun_target(line).is_some()
    {
        return true;
    }
    if raw.starts_with("    ") && matches_known_test(line, known_tests) {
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
        "=== RUN ",
        "--- PASS: ",
        "ok  \t",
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
