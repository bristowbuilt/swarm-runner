//! Structured test-count parsing for `cargo test`, `swift test` (`XCTest` and Swift Testing),
//! `JUnit` XML, `pytest`, TAP, `go test` (`-v` and `-json`), and Python `unittest` output.

/// Tests run and tests failed, as reported by a test runner's own summary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TestCounts {
    /// Tests that ran (passed + failed; ignored/skipped excluded).
    pub total: u32,
    pub failed: u32,
}

/// Parses the first recognized summary format, in order: `cargo test` (`test result:` lines,
/// summed across binaries), `swift test` (`XCTest` `Executed …` plus Swift Testing `Test run with …`,
/// summed), `JUnit` `<testsuite tests= failures= errors=>`, `pytest`
/// (`1 failed, 2 passed in 0.1s`), TAP (`1..N` plus `not ok` lines), and `go test` (`-json`
/// test events or `-v` `--- PASS:` / `--- FAIL:` lines), then Python `unittest`
/// (`Ran …` followed by `OK` or `FAILED (…)`).
///
/// `None` means no runner summary was found, i.e. the tests never ran (build/collection error).
pub fn parse_test_counts(output: &str) -> Option<TestCounts> {
    test_counts_with_subtests(output).map(|(counts, _)| counts)
}

/// The optional raw event count is present only if we reconciled a complete
/// set of Python subtest diagnostics with the runner's own summary.
pub(crate) fn test_counts_with_subtests(output: &str) -> Option<(TestCounts, Option<u32>)> {
    parse_cargo(output)
        .or_else(|| parse_swift(output))
        .or_else(|| parse_junit(output))
        .or_else(|| parse_pytest(output))
        .or_else(|| parse_tap(output))
        .or_else(|| parse_go(output))
        .map(|counts| (counts, None))
        .or_else(|| parse_unittest(output))
}

/// `true` when `output` carries a compiler/collection error marker. Rust/Python/TS/Go runs can
/// fail to compile one target after another target already printed a summary, whereas `swift test`
/// builds the whole graph before running any test, so Swift compiler diagnostics are treated as a
/// build failure only when no test summary was parsed (preventing diagnostic strings logged inside
/// running tests from overriding real test counts).
pub fn has_build_error(output: &str) -> bool {
    const MARKERS: [&str; 7] = [
        "error: could not compile",
        "error[E",
        "ERROR collecting",
        "error TS",
        "SyntaxError:",
        "[build failed]",
        "\"Action\":\"build-fail\"",
    ];
    const SWIFT_MARKERS: [&str; 3] = [
        "error: compile command failed",
        "error: emit-module command failed",
        "error: Invalid manifest",
    ];
    MARKERS.iter().any(|m| output.contains(m))
        || output.lines().any(is_unittest_loader_error)
        || (parse_test_counts(output).is_none()
            && (SWIFT_MARKERS.iter().any(|m| output.contains(m))
                || output.lines().any(is_swift_compiler_error)))
}

/// Discovery reports its synthetic failed test in the verbose status line and error header, as
/// `(unittest.loader._FailedTest.name)`, or without `.name` before Python 3.11.
fn is_unittest_loader_error(line: &str) -> bool {
    let line = line.trim();
    line.strip_prefix("ERROR: ")
        .or_else(|| line.strip_suffix(" ... ERROR"))
        .and_then(|test| test.split_once(' '))
        .is_some_and(|(_, id)| id.starts_with("(unittest.loader._FailedTest") && id.ends_with(')'))
}

/// `Foo.swift:12:5: error: …` (a compiler diagnostic has line *and* column; an `XCTest` failure
/// prints `Foo.swift:12: error: …` with only a line, so it never matches).
fn is_swift_compiler_error(line: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    line.match_indices(".swift:").any(|(idx, m)| {
        let mut parts = line.get(idx + m.len()..).unwrap_or_default().splitn(3, ':');
        matches!(
            (parts.next(), parts.next(), parts.next()),
            (Some(l), Some(c), Some(tail)) if digits(l) && digits(c) && tail.starts_with(" error:")
        )
    })
}

/// The integer immediately before the first `label` in `text`, else 0.
fn count_before(text: &str, label: &str) -> u32 {
    text.find(label)
        .and_then(|idx| text.get(..idx))
        .and_then(|head| head.rsplit(|c: char| !c.is_ascii_digit()).next())
        .and_then(|digits| digits.parse().ok())
        .unwrap_or(0)
}

fn parse_cargo(output: &str) -> Option<TestCounts> {
    let mut counts: Option<TestCounts> = None;
    for line in output.lines() {
        let Some(rest) = line.trim().strip_prefix("test result: ") else {
            continue;
        };
        let (passed, failed) = (count_before(rest, " passed"), count_before(rest, " failed"));
        let c = counts.get_or_insert_with(TestCounts::default);
        c.total = c.total.saturating_add(passed.saturating_add(failed));
        c.failed = c.failed.saturating_add(failed);
    }
    counts
}

/// The number before the first word in `words` that `is_label` accepts, if any.
fn number_before<'a>(words: &[&'a str], is_label: impl Fn(&'a str) -> bool) -> Option<u32> {
    words.windows(2).find_map(|pair| match pair {
        [n, w] if is_label(w) => n.parse().ok(),
        _ => None,
    })
}

const fn is_test_word(w: &str) -> bool {
    matches!(w.as_bytes(), b"test" | b"tests")
}

/// `Executed <N> test(s), with [<S> test(s) skipped and ]<F> failure(s) …` as (ran, failed).
fn parse_executed(line: &str) -> Option<TestCounts> {
    let rest = line.trim().strip_prefix("Executed ")?;
    let words: Vec<&str> = rest
        .split_whitespace()
        .map(|w| w.trim_end_matches(','))
        .collect();
    let executed = number_before(&words, is_test_word)?;
    let failed = number_before(&words, |w| matches!(w, "failure" | "failures"))?;
    let skipped = words
        .windows(3)
        .find_map(|w| match w {
            [n, t, "skipped"] if is_test_word(t) => n.parse().ok(),
            _ => None,
        })
        .unwrap_or(0u32);
    Some(TestCounts {
        total: executed.saturating_sub(skipped),
        failed,
    })
}

/// `XCTest` prints an `Executed …` line after every suite (each class, each `.xctest` bundle,
/// then `Selected tests` / `All tests`). Sums the outermost tier present so classes are never
/// double-counted while multi-bundle / multi-process runs add up: all `All tests` blocks, else
/// all `Selected tests` blocks, else all `.xctest` bundles, else the last `Executed` line.
fn parse_xctest(output: &str) -> Option<TestCounts> {
    let mut suite = "";
    let mut executed: Vec<(&str, TestCounts)> = Vec::new();
    for line in output.lines() {
        if let Some(rest) = line.trim().strip_prefix("Test Suite '") {
            suite = rest.split('\'').next().unwrap_or_default();
        } else if let Some(counts) = parse_executed(line) {
            executed.push((suite, counts));
        }
    }
    let sum_matching = |pred: fn(&str) -> bool| -> Option<TestCounts> {
        let mut total: Option<TestCounts> = None;
        for (s, c) in &executed {
            if pred(s) {
                total = Some(sum(total.unwrap_or_default(), *c));
            }
        }
        total
    };
    sum_matching(|s| s == "All tests")
        .or_else(|| sum_matching(|s| s == "Selected tests"))
        .or_else(|| sum_matching(|s| s.ends_with(".xctest")))
        .or_else(|| executed.last().map(|(_, c)| *c))
}

/// Swift Testing's `✔ Test run with <N> tests in <M> suites passed …` /
/// `✘ Test run with <N> tests in <M> suites failed … with <K> issues.` (summed if repeated).
fn parse_swift_testing(output: &str) -> Option<TestCounts> {
    let mut counts: Option<TestCounts> = None;
    for line in output.lines() {
        let Some((_, rest)) = line.split_once("Test run with ") else {
            continue;
        };
        let words: Vec<&str> = rest
            .split_whitespace()
            .map(|w| w.trim_end_matches(['.', ',']))
            .collect();
        let Some(total) = number_before(&words, is_test_word) else {
            continue;
        };
        let failed = if words.contains(&"failed") {
            number_before(&words, |w| matches!(w, "issue" | "issues")).unwrap_or(1)
        } else {
            0
        };
        let run = TestCounts { total, failed };
        counts = Some(sum(counts.unwrap_or_default(), run));
    }
    counts
}

const fn sum(a: TestCounts, b: TestCounts) -> TestCounts {
    TestCounts {
        total: a.total.saturating_add(b.total),
        failed: a.failed.saturating_add(b.failed),
    }
}

/// `swift test` runs `XCTest` and then Swift Testing; both summaries add up. `None` when
/// neither printed one.
fn parse_swift(output: &str) -> Option<TestCounts> {
    match (parse_xctest(output), parse_swift_testing(output)) {
        (None, None) => None,
        (a, b) => Some(sum(a.unwrap_or_default(), b.unwrap_or_default())),
    }
}

fn xml_attr(tag: &str, name: &str) -> u32 {
    let needle = format!(" {name}=\"");
    tag.find(&needle)
        .and_then(|i| tag.get(i + needle.len()..))
        .and_then(|rest| rest.split('"').next())
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}

fn parse_junit(output: &str) -> Option<TestCounts> {
    let mut counts: Option<TestCounts> = None;
    for (idx, _) in output.match_indices("<testsuite") {
        let Some(rest) = output.get(idx + "<testsuite".len()..) else {
            continue;
        };
        // Skip the aggregate `<testsuites>` wrapper so suites are not double-counted.
        if !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let tag = rest.split('>').next().unwrap_or_default();
        let failed = xml_attr(tag, "failures").saturating_add(xml_attr(tag, "errors"));
        let c = counts.get_or_insert_with(TestCounts::default);
        c.total = c.total.saturating_add(xml_attr(tag, "tests"));
        c.failed = c.failed.saturating_add(failed);
    }
    counts
}

fn parse_pytest(output: &str) -> Option<TestCounts> {
    for line in output.lines().rev() {
        let line = line.trim().trim_matches('=').trim();
        let Some((counts, _duration)) = line.rsplit_once(" in ") else {
            continue;
        };
        let (mut passed, mut failed, mut errors, mut valid) = (0u32, 0u32, 0u32, true);
        for piece in counts.split(", ") {
            let Some((n, word)) = piece.trim().split_once(' ') else {
                valid = false;
                break;
            };
            let Ok(n) = n.parse::<u32>() else {
                valid = false;
                break;
            };
            match word {
                "passed" => passed = passed.saturating_add(n),
                "failed" => failed = failed.saturating_add(n),
                "error" | "errors" => errors = errors.saturating_add(n),
                "skipped" | "xfailed" | "xpassed" | "warning" | "warnings" | "deselected"
                | "rerun" => {}
                _ => {
                    valid = false;
                    break;
                }
            }
        }
        if !valid {
            continue;
        }
        // Only errors (no test ran) means collection failed: nothing compiled.
        if passed == 0 && failed == 0 {
            return None;
        }
        return Some(TestCounts {
            total: passed.saturating_add(failed).saturating_add(errors),
            failed: failed.saturating_add(errors),
        });
    }
    None
}

fn parse_tap(output: &str) -> Option<TestCounts> {
    let total = output.lines().find_map(|l| {
        l.trim()
            .strip_prefix("1..")
            .and_then(|n| n.split_whitespace().next())
            .and_then(|n| n.parse::<u32>().ok())
    })?;
    let failed = output
        .lines()
        .filter(|l| l.trim_start().starts_with("not ok"))
        .count();
    Some(TestCounts {
        total,
        failed: u32::try_from(failed).unwrap_or(u32::MAX),
    })
}

#[derive(serde::Deserialize)]
struct GoTestEvent {
    #[serde(rename = "Action")]
    action: Option<String>,
    #[serde(rename = "Test")]
    test: Option<String>,
}

/// Parses `go test -json` NDJSON output, counting test-level `"pass"` and `"fail"` events (those
/// with a non-empty `"Test"` field) and ignoring package-level, `"skip"`, and `"output"` events.
fn parse_go_json(output: &str) -> Option<TestCounts> {
    let mut counts: Option<TestCounts> = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<GoTestEvent>(trimmed) else {
            continue;
        };
        if ev.test.as_deref().is_none_or(str::is_empty) {
            continue;
        }
        let failed = match ev.action.as_deref() {
            Some("pass") => false,
            Some("fail") => true,
            _ => continue,
        };
        let c = counts.get_or_insert_with(TestCounts::default);
        c.total = c.total.saturating_add(1);
        if failed {
            c.failed = c.failed.saturating_add(1);
        }
    }
    counts
}

/// Parses `go test -v` output, counting `--- PASS:` and `--- FAIL:` lines (including indented
/// subtests across multiple packages) while excluding `--- SKIP:` lines.
fn parse_go_verbose(output: &str) -> Option<TestCounts> {
    let mut counts: Option<TestCounts> = None;
    for line in output.lines() {
        let trimmed = line.trim_start();
        let failed = if trimmed.starts_with("--- PASS:") {
            false
        } else if trimmed.starts_with("--- FAIL:") {
            true
        } else {
            continue;
        };
        let c = counts.get_or_insert_with(TestCounts::default);
        c.total = c.total.saturating_add(1);
        if failed {
            c.failed = c.failed.saturating_add(1);
        }
    }
    counts
}

fn parse_go(output: &str) -> Option<TestCounts> {
    parse_go_json(output).or_else(|| parse_go_verbose(output))
}

fn parse_unittest(output: &str) -> Option<(TestCounts, Option<u32>)> {
    let mut lines = output
        .lines()
        .rev()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .peekable();
    while let Some(status) = lines.next() {
        if let Some((counts, errors, failures)) =
            lines.peek().and_then(|ran| unittest_summary(ran, status))
        {
            // "Ran" counts test methods. "FAILED" counts individual events,
            // including several failing subTests in one method. Never increase
            // the suite size or clamp an impossible result to make it fit.
            if counts.failed > 1 {
                let report = lines.skip(1).take_while(|l| !l.starts_with("Ran "));
                if let Some(failed) = failing_methods(report, errors, failures) {
                    let unexpected = counts.failed.checked_sub(errors.checked_add(failures)?)?;
                    let failed = failed.checked_add(unexpected)?;
                    return (failed <= counts.total)
                        .then_some((TestCounts { failed, ..counts }, Some(counts.failed)));
                }
            }
            return (counts.failed <= counts.total).then_some((counts, None));
        }
    }
    None
}

/// A diagnostic starts with e.g. `ERROR: test_x (m.C.test_x) (value=1)`.
/// Include the method name for Python versions that print just `(m.C)`.
fn failing_methods<'a>(
    lines: impl Iterator<Item = &'a str>,
    mut errors: u32,
    mut failures: u32,
) -> Option<u32> {
    let mut methods = std::collections::BTreeSet::new();
    let mut ordinary = std::collections::BTreeSet::new();
    let mut has_subtests = false;
    for line in lines {
        let test = if let Some(test) = line.strip_prefix("ERROR: ") {
            errors = errors.checked_sub(1)?;
            test
        } else if let Some(test) = line.strip_prefix("FAIL: ") {
            failures = failures.checked_sub(1)?;
            test
        } else {
            continue;
        };
        let (id, suffix) = test.split_once(')')?;
        let (method, class) = id.split_once(" (")?;
        if method.is_empty() || class.is_empty() || method.contains(' ') || class.contains(' ') {
            return None;
        }
        if suffix.is_empty() {
            if !ordinary.insert(id) {
                return None;
            }
        } else {
            if !(suffix.starts_with(" (") && suffix.ends_with(')')
                || suffix.starts_with(" [") && (suffix.ends_with(']') || suffix.ends_with(')')))
            {
                return None;
            }
            has_subtests = true;
        }
        methods.insert(id);
    }
    if errors != 0 || failures != 0 || !has_subtests {
        return None;
    }
    u32::try_from(methods.len()).ok()
}

fn unittest_summary(ran: &str, status: &str) -> Option<(TestCounts, u32, u32)> {
    let (tests, elapsed) = ran.strip_prefix("Ran ")?.split_once(" in ")?;
    let (total, test_word) = tests.split_once(' ')?;
    if !is_test_word(test_word) {
        return None;
    }
    elapsed.strip_suffix('s')?.parse::<f64>().ok()?;
    let mut counts = TestCounts {
        total: total.parse().ok()?,
        failed: 0,
    };
    if status == "OK" {
        return Some((counts, 0, 0));
    }
    let (status, fields) = status.split_once(" (")?;
    if !matches!(status, "OK" | "FAILED") {
        return None;
    }
    let (mut errors, mut failures) = (0, 0);
    let mut seen = std::collections::BTreeSet::new();
    for field in fields.strip_suffix(')')?.split(", ") {
        let (key, value) = field.split_once('=')?;
        if !seen.insert(key) {
            return None;
        }
        let value = value.parse().ok()?;
        match key {
            "skipped" => counts.total = counts.total.saturating_sub(value),
            "expected failures" => {}
            "failures" | "errors" | "unexpected successes" if status == "FAILED" => {
                counts.failed = counts.failed.checked_add(value)?;
                match key {
                    "errors" => errors = value,
                    "failures" => failures = value,
                    _ => {}
                }
            }
            _ => return None,
        }
    }
    Some((counts, errors, failures))
}
