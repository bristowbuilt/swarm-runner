//! Unstructured test-runner output parsers and volatile summary filters shared by
//! [`crate::baseline_parse`].

use std::collections::BTreeSet;

/// Result of extracting failing test names and verifying runner-reported counts.
pub(crate) struct ExtractedTests {
    pub tests: BTreeSet<String>,
    pub unparsed: bool,
}

#[derive(Default)]
struct RunnerAcc {
    tests: BTreeSet<String>,
    bare_libtest: BTreeSet<String>,
    unparsed: bool,
    in_failures_list: bool,
    bin_names: Vec<String>,
    bin_reported: Option<usize>,
    libtest_reported_total: usize,
    libtest_extracted_total: usize,
    nextest_reported: usize,
    pytest_reported: usize,
    pytest_extracted: usize,
}

impl RunnerAcc {
    fn flush_bin(&mut self, target: Option<&str>) {
        if let Some(rep) = self.bin_reported.take() {
            let mut local = BTreeSet::new();
            for name in self.bin_names.drain(..) {
                let qualified = match target {
                    Some(t) if !t.is_empty() => format!("{t}::{name}"),
                    _ => name,
                };
                if !local.insert(qualified.clone()) {
                    self.unparsed = true;
                }
                self.tests.insert(qualified);
            }
            self.libtest_extracted_total = self.libtest_extracted_total.saturating_add(local.len());
            if rep > 0 && local.len() != rep {
                self.unparsed = true;
            }
        } else {
            self.bin_names.clear();
        }
    }

    fn feed_line(&mut self, raw: &str) {
        let line = raw.trim();
        if self.in_failures_list {
            if raw.starts_with("    ") && !line.is_empty() && !line.starts_with("---- ") {
                self.bin_names.push(line.to_owned());
                return;
            }
            self.in_failures_list = false;
        }
        if line == "failures:" {
            self.in_failures_list = true;
        } else if let Some(target) = parse_cargo_rerun_target(line) {
            self.flush_bin(Some(target));
        } else if let Some(n) = parse_libtest_failed_count(line) {
            if self.bin_reported.is_some() {
                self.flush_bin(None);
            }
            self.libtest_reported_total = self.libtest_reported_total.saturating_add(n);
            self.bin_reported = Some(n);
        } else if let Some((n, non_fail_issue)) = parse_nextest_summary(line) {
            self.nextest_reported = self.nextest_reported.saturating_add(n);
            self.unparsed |= non_fail_issue;
        } else if let Some((n, has_err)) = parse_pytest_summary(line) {
            self.pytest_reported = n;
            self.unparsed |= has_err;
        } else if let Some(name) = parse_pytest_fail_line(line) {
            if self.tests.insert(name) {
                self.pytest_extracted = self.pytest_extracted.saturating_add(1);
            }
        } else if let Some(name) = parse_libtest_inline_failure(line) {
            self.bare_libtest.insert(name);
        } else if let Some(name) = parse_single_test_failure(line) {
            self.tests.insert(name);
        }
    }

    fn finish(mut self) -> ExtractedTests {
        self.flush_bin(None);
        if self.libtest_reported_total == 0 {
            self.tests.extend(self.bare_libtest);
        } else if self.libtest_extracted_total != self.libtest_reported_total
            || self.tests.len() < self.libtest_reported_total
        {
            self.unparsed = true;
        }
        if self.nextest_reported > 0 && self.tests.len() < self.nextest_reported {
            self.unparsed = true;
        }
        if self.pytest_reported > 0 && self.pytest_extracted != self.pytest_reported {
            self.unparsed = true;
        }
        ExtractedTests {
            tests: self.tests,
            unparsed: self.unparsed,
        }
    }
}

/// Extracts failing test names and verifies extracted counts against runner-reported counts.
pub(crate) fn extract_tests_and_counts(output: &str) -> ExtractedTests {
    let mut acc = RunnerAcc::default();
    for raw in output.lines() {
        acc.feed_line(raw);
    }
    acc.finish()
}

pub(crate) fn parse_cargo_rerun_target(line: &str) -> Option<&str> {
    let rest = line
        .strip_prefix("error: test failed, to rerun pass `")
        .or_else(|| line.strip_prefix("error: doctest failed, to rerun pass `"))?;
    rest.strip_suffix('`').filter(|s| !s.is_empty())
}

fn parse_libtest_inline_failure(line: &str) -> Option<String> {
    if let Some(rest) = line.strip_prefix("test ")
        && let Some(name) = rest.strip_suffix(" ... FAILED")
    {
        let name = name.trim();
        if !name.is_empty() {
            return Some(name.to_owned());
        }
    }
    if let Some(name) = line.strip_suffix(" --- FAILED") {
        let name = name.trim();
        if !name.is_empty() && !name.contains(' ') {
            return Some(name.to_owned());
        }
    }
    None
}

/// Parses pytest `FAILED <node_id>[ - <reason>]` without cutting inside `[...]` params.
pub(crate) fn parse_pytest_fail_line(line: &str) -> Option<String> {
    let rest = line.strip_prefix("FAILED ")?;
    let mut depth: usize = 0;
    let bytes = rest.as_bytes();
    let mut cut = rest.len();
    for (idx, &b) in bytes.iter().enumerate() {
        match b {
            b'[' => depth = depth.saturating_add(1),
            b']' => depth = depth.saturating_sub(1),
            b' ' if depth == 0 && rest[idx..].starts_with(" - ") => {
                cut = idx;
                break;
            }
            _ => {}
        }
    }
    let node = rest[..cut].trim();
    (!node.is_empty() && !node.starts_with('(')).then(|| node.to_owned())
}

fn parse_pytest_summary(line: &str) -> Option<(usize, bool)> {
    let body = line.trim_matches('=').trim();
    if !body.contains(" in ") || !body.ends_with('s') {
        return None;
    }
    let before_in = body.rsplit_once(" in ")?.0;
    let mut failed = 0usize;
    let mut saw_failed = false;
    let mut has_error = false;
    for part in before_in.split(',') {
        let p = part.trim();
        if let Some(num) = p.strip_suffix(" failed")
            && let Ok(n) = num.trim().parse::<usize>()
        {
            failed = failed.saturating_add(n);
            saw_failed = true;
        }
        if (p.ends_with(" error") || p.ends_with(" errors"))
            && p.split_whitespace()
                .next()
                .is_some_and(|w| w.parse::<usize>().is_ok_and(|n| n > 0))
        {
            has_error = true;
        }
    }
    (saw_failed || has_error).then_some((failed, has_error))
}

pub(crate) fn parse_single_test_failure(line: &str) -> Option<String> {
    if let Some(name) = parse_libtest_inline_failure(line) {
        return Some(name);
    }
    if let Some(name) = parse_nextest_fail_line(line) {
        return Some(name);
    }
    if let Some(rest) = line.strip_prefix("--- FAIL: ") {
        let name = rest.split_whitespace().next().unwrap_or("").trim();
        if !name.is_empty() {
            return Some(name.to_owned());
        }
    }
    if let Some(rest) = line.strip_prefix("Test Case '")
        && let Some((name, after)) = rest.split_once("' ")
        && after.starts_with("failed")
    {
        let name = name.trim();
        if !name.is_empty() {
            return Some(name.to_owned());
        }
    }
    if let Some(rest) = line.strip_prefix("✘ Test ")
        && let Some((name, _)) = rest.split_once(" failed after ")
    {
        let name = name.trim();
        if !name.is_empty() {
            return Some(format!("swift-testing:{name}"));
        }
    }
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

/// Volatile runner timing/timestamp/count summary lines that must never enter a signature.
pub(crate) fn is_volatile_summary_line(line: &str) -> bool {
    if parse_pytest_summary(line).is_some() {
        return true;
    }
    if line.starts_with("Ran ") && line.contains(" test") {
        return true;
    }
    for prefix in [
        "Start at ",
        "Duration ",
        "Time: ",
        "Test Files ",
        "Test Suites:",
        "Tests:",
        "Tests  ",
        "Snapshots:",
        "Ran all test suites",
        "ℹ tests ",
        "ℹ suites ",
        "ℹ pass ",
        "ℹ fail ",
        "ℹ cancelled ",
        "ℹ skipped ",
        "ℹ todo ",
        "ℹ duration_ms ",
        "TAP version ",
        "# tests ",
        "# suites ",
        "# pass ",
        "# fail ",
        "# cancelled ",
        "# skipped ",
        "# todo ",
        "# duration_ms ",
        "duration_ms:",
        "Build complete!",
        "Executed ",
        "Test Suite '",
        "◇ ",
        "✔ ",
        "↳ ",
        "✘ Suite ",
        "✘ Test run ",
        "bun test v",
    ] {
        if line.starts_with(prefix) {
            return true;
        }
    }
    false
}
