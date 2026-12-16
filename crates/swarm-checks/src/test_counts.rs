//! Structured test-count parsing for `cargo test`, `JUnit` XML, `pytest` and TAP output.

/// Tests run and tests failed, as reported by a test runner's own summary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TestCounts {
    /// Tests that ran (passed + failed; ignored/skipped excluded).
    pub total: u32,
    pub failed: u32,
}

/// Parses the first recognized summary format, in order: `cargo test` (`test result:` lines,
/// summed across binaries), `JUnit` `<testsuite tests= failures= errors=>`, `pytest`
/// (`1 failed, 2 passed in 0.1s`), TAP (`1..N` plus `not ok` lines).
///
/// `None` means no runner summary was found, i.e. the tests never ran (build/collection error).
pub fn parse_test_counts(output: &str) -> Option<TestCounts> {
    parse_cargo(output)
        .or_else(|| parse_junit(output))
        .or_else(|| parse_pytest(output))
        .or_else(|| parse_tap(output))
}

/// `true` when `output` carries a compiler/collection error marker, even if some other test
/// binary in the same run still printed a summary.
pub fn has_build_error(output: &str) -> bool {
    const MARKERS: [&str; 5] = [
        "error: could not compile",
        "error[E",
        "ERROR collecting",
        "error TS",
        "SyntaxError:",
    ];
    MARKERS.iter().any(|m| output.contains(m))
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
