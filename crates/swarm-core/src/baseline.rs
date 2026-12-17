//! Baseline check state, failure fingerprinting, and honest comparison against recorded
//! pre-existing baseline failures. Pure string/set logic only (no I/O).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::gates::ProofKind;

/// `DecisionCard::gate_id` on a red-baseline pause card (distinguishes it from an
/// environment-fault card where the check could not run at all).
pub const BASELINE_RED_GATE_ID: &str = "baseline_red";

/// Owner card option: fix the machine or base commit and re-run the baseline check.
pub const BASELINE_RERUN_CHOICE: &str = "Fix & Re-run Baseline";

/// Owner card option: record the observed base failures as known and start the run.
pub const BASELINE_PROCEED_CHOICE: &str = "Proceed with Known Failures";

/// Whether `choice` asks to proceed past a red baseline with its failures recorded as known.
pub fn is_baseline_proceed_choice(choice: Option<&str>) -> bool {
    let Some(raw) = choice.map(str::trim).filter(|c| !c.is_empty()) else {
        return false;
    };
    let lower = raw.to_ascii_lowercase();
    lower == BASELINE_PROCEED_CHOICE.to_ascii_lowercase()
        || lower == "proceed"
        || lower.starts_with("proceed with")
}

/// Fingerprint of a check failure for honest comparison between the untouched base commit
/// and a later final check on the run's changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureSignature {
    pub kind: ProofKind,
    /// Labels of failing commands/jigs parsed from the check summary, sorted and deduplicated.
    #[serde(default)]
    pub failed_commands: Vec<String>,
    /// Failing test names parsed from standard test runner output, sorted and deduplicated.
    #[serde(default)]
    pub failed_tests: Vec<String>,
    /// Non-empty trimmed lines of failing output (excluding section headers), used only when
    /// neither side has parsed test names so a changed error on the same command is never
    /// misclassified as inherited.
    #[serde(default)]
    pub output_lines: Vec<String>,
}

/// One failure observed on the untouched base commit before any agent turn ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineFailure {
    /// Step record id of the baseline proof (e.g. `proof-1`).
    pub step: String,
    pub signature: FailureSignature,
    pub summary: String,
    #[serde(default)]
    pub output_excerpt: Option<String>,
}

/// Lifecycle of the mandatory baseline check on the untouched base commit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BaselineState {
    /// Not yet proved on this run.
    #[default]
    Pending,
    /// Full check passed on the untouched base commit.
    Passed,
    /// Full check ran and failed on the untouched base commit; waiting for the owner.
    Failed { failure: BaselineFailure },
    /// Owner explicitly chose to proceed with these recorded baseline failures as known facts.
    Proceeded { failures: Vec<BaselineFailure> },
}

impl BaselineState {
    /// Whether the baseline gate has been cleared (either passed or explicitly proceeded).
    pub const fn is_settled(&self) -> bool {
        matches!(self, Self::Passed | Self::Proceeded { .. })
    }

    pub const fn is_proceeded(&self) -> bool {
        matches!(self, Self::Proceeded { .. })
    }

    /// Recorded known baseline failures (non-empty only after the owner chose to proceed).
    pub fn known_failures(&self) -> &[BaselineFailure] {
        match self {
            Self::Proceeded { failures } => failures,
            Self::Pending | Self::Passed | Self::Failed { .. } => &[],
        }
    }
}

/// Result of comparing a final-check failure against the run's recorded baseline failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BaselineMatch {
    /// Same check and identical (or subset of) recorded baseline failure(s).
    Inherited { detail: String },
    /// New failure(s), or cannot honestly confirm it matches the baseline.
    New { reason: String },
}

/// Builds a [`FailureSignature`] from a check's kind, summary, and captured output.
pub fn extract_failure_signature(
    kind: &ProofKind,
    summary: &str,
    output: Option<&str>,
) -> FailureSignature {
    let failed_commands = extract_failed_commands(summary);
    let text = output.unwrap_or("");
    let failed_tests = extract_failed_tests(text);
    let output_lines = if failed_tests.is_empty() {
        extract_output_lines(text)
    } else {
        Vec::new()
    };
    FailureSignature {
        kind: kind.clone(),
        failed_commands,
        failed_tests,
        output_lines,
    }
}

/// Compares `current` against the owner-acknowledged `known` baseline failures.
///
/// Simple and honest rule:
/// - Same check kind (`ProofKind`).
/// - No newly failing command beyond the baseline's failing commands.
/// - When both baseline and current have parsed failing test names, every current failing test
///   must appear in the baseline's failing tests.
/// - When only one side has parsed failing test names (for example, the code stopped compiling
///   so tests never ran), treat it as new and say so.
/// - When neither side has parsed test names, require the same failing command(s) AND that
///   every non-empty failing output line in `current` was already present in the baseline
///   (and at least one command or output line exists to match on). Where we cannot tell, treat
///   as new and say so.
pub fn compare_failure_to_baseline(
    known: &[BaselineFailure],
    current: &FailureSignature,
) -> BaselineMatch {
    let matching: Vec<&FailureSignature> = known
        .iter()
        .map(|f| &f.signature)
        .filter(|sig| sig.kind == current.kind)
        .collect();
    if matching.is_empty() {
        return BaselineMatch::New {
            reason: format!("no recorded baseline failure for {:?}", current.kind),
        };
    }

    let base_cmds: BTreeSet<&str> = matching
        .iter()
        .flat_map(|s| s.failed_commands.iter().map(String::as_str))
        .collect();
    let new_cmds: Vec<&str> = current
        .failed_commands
        .iter()
        .map(String::as_str)
        .filter(|c| !base_cmds.contains(c))
        .collect();
    if !new_cmds.is_empty() {
        return BaselineMatch::New {
            reason: format!(
                "new failing command(s) not in baseline: {}",
                new_cmds.join(", ")
            ),
        };
    }

    let base_tests: BTreeSet<&str> = matching
        .iter()
        .flat_map(|s| s.failed_tests.iter().map(String::as_str))
        .collect();
    match (base_tests.is_empty(), current.failed_tests.is_empty()) {
        (false, false) => {
            let new_tests: Vec<&str> = current
                .failed_tests
                .iter()
                .map(String::as_str)
                .filter(|t| !base_tests.contains(t))
                .collect();
            if new_tests.is_empty() {
                BaselineMatch::Inherited {
                    detail: format!(
                        "inherited from baseline (same failing test(s): {})",
                        current.failed_tests.join(", ")
                    ),
                }
            } else {
                BaselineMatch::New {
                    reason: format!(
                        "new failing test(s) not in baseline: {}",
                        new_tests.join(", ")
                    ),
                }
            }
        }
        (false, true) => BaselineMatch::New {
            reason: "cannot match against baseline test failures (current failure has no parsed \
                     failing test names; treating as new)"
                .to_owned(),
        },
        (true, false) => BaselineMatch::New {
            reason: format!(
                "current check reports failing test(s) ({}) not recorded in baseline; treating as new",
                current.failed_tests.join(", ")
            ),
        },
        (true, true) => compare_output_lines(&matching, current),
    }
}

fn compare_output_lines(
    matching: &[&FailureSignature],
    current: &FailureSignature,
) -> BaselineMatch {
    if current.failed_commands.is_empty() && current.output_lines.is_empty() {
        return BaselineMatch::New {
            reason: "cannot identify failing command or output to compare with baseline; \
                     treating as new"
                .to_owned(),
        };
    }
    let base_lines: BTreeSet<&str> = matching
        .iter()
        .flat_map(|s| s.output_lines.iter().map(String::as_str))
        .collect();
    let extra_lines = current
        .output_lines
        .iter()
        .filter(|line| !base_lines.contains(line.as_str()))
        .count();
    if extra_lines > 0 || (current.output_lines.is_empty() && !base_lines.is_empty()) {
        return BaselineMatch::New {
            reason: "failing output differs from recorded baseline; cannot confirm \
                     inherited, treating as new"
                .to_owned(),
        };
    }
    let what = if current.failed_commands.is_empty() {
        "same failure output".to_owned()
    } else {
        format!(
            "same failing command(s): {}",
            current.failed_commands.join(", ")
        )
    };
    BaselineMatch::Inherited {
        detail: format!("inherited from baseline ({what})"),
    }
}

/// Parses failing command/jig labels from the check runner's structured summary:
/// e.g. `"full check: rust: failed (exit 1); checks: `cmd a`: failed (exit 2)"`.
fn extract_failed_commands(summary: &str) -> Vec<String> {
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

/// Extracts failing test names from standard test runner output lines.
fn extract_failed_tests(output: &str) -> Vec<String> {
    let mut out = BTreeSet::new();
    for raw in output.lines() {
        let line = raw.trim();
        // Rust `cargo test` / libtest: `test module::name ... FAILED`
        if let Some(rest) = line.strip_prefix("test ")
            && let Some(name) = rest.strip_suffix(" ... FAILED")
        {
            let name = name.trim();
            if !name.is_empty() {
                out.insert(name.to_owned());
            }
            continue;
        }
        // pytest: `FAILED path/to/test.py::test_name` (optionally followed by ` - reason`)
        if let Some(rest) = line.strip_prefix("FAILED ") {
            let node = rest.split(" - ").next().unwrap_or(rest).trim();
            if !node.is_empty() && !node.starts_with('(') {
                out.insert(node.to_owned());
            }
            continue;
        }
        // Go: `--- FAIL: TestName (0.00s)`
        if let Some(rest) = line.strip_prefix("--- FAIL: ") {
            let name = rest.split_whitespace().next().unwrap_or("").trim();
            if !name.is_empty() {
                out.insert(name.to_owned());
            }
            continue;
        }
        // Swift XCTest: `Test Case '-[Suite testName]' failed (0.01 seconds).`
        if let Some(rest) = line.strip_prefix("Test Case '")
            && let Some((name, after)) = rest.split_once("' ")
            && after.starts_with("failed")
        {
            let name = name.trim();
            if !name.is_empty() {
                out.insert(name.to_owned());
            }
            continue;
        }
        // Jest / Vitest: `FAIL path/test.ts` or `× test name` / `✕ test name`
        for prefix in ["× ", "✕ ", "FAIL: ", "FAILED: "] {
            if let Some(rest) = line.strip_prefix(prefix) {
                let name = rest.trim();
                if !name.is_empty() {
                    out.insert(name.to_owned());
                }
            }
        }
    }
    out.into_iter().collect()
}

/// Non-empty trimmed output lines excluding runner section headers (`== label ==`), bounded.
fn extract_output_lines(output: &str) -> Vec<String> {
    let mut out = BTreeSet::new();
    for raw in output.lines() {
        let line = raw.trim();
        if line.is_empty() || (line.starts_with("== ") && line.ends_with(" ==")) {
            continue;
        }
        out.insert(line.to_owned());
        if out.len() >= 200 {
            break;
        }
    }
    out.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bf(summary: &str, output: &str) -> BaselineFailure {
        BaselineFailure {
            step: "proof-1".to_owned(),
            signature: extract_failure_signature(&ProofKind::FullCheck, summary, Some(output)),
            summary: summary.to_owned(),
            output_excerpt: Some(output.to_owned()),
        }
    }

    #[test]
    fn identical_rust_test_failure_is_inherited_and_new_test_is_new() {
        let base = vec![bf(
            "full check: rust: failed (exit 1)",
            "running 2 tests\ntest a::ok ... ok\ntest b::legacy ... FAILED\n",
        )];
        let same = extract_failure_signature(
            &ProofKind::FullCheck,
            "full check: rust: failed (exit 1)",
            Some("running 3 tests\ntest a::ok ... ok\ntest b::legacy ... FAILED\n"),
        );
        assert!(matches!(
            compare_failure_to_baseline(&base, &same),
            BaselineMatch::Inherited { .. }
        ));

        let with_new = extract_failure_signature(
            &ProofKind::FullCheck,
            "full check: rust: failed (exit 1)",
            Some("test b::legacy ... FAILED\ntest c::broken ... FAILED\n"),
        );
        assert!(matches!(
            compare_failure_to_baseline(&base, &with_new),
            BaselineMatch::New { reason } if reason.contains("c::broken")
        ));

        let compile_err = extract_failure_signature(
            &ProofKind::FullCheck,
            "full check: rust: failed (exit 1)",
            Some("error[E0308]: mismatched types\n"),
        );
        assert!(matches!(
            compare_failure_to_baseline(&base, &compile_err),
            BaselineMatch::New { .. }
        ));
    }

    #[test]
    fn custom_command_matches_only_when_command_and_output_match() {
        let base = vec![bf(
            "full checks: `lint.sh`: failed (exit 1)",
            "== lint.sh ==\nlegacy warning in old.rs\n",
        )];
        let same = extract_failure_signature(
            &ProofKind::FullCheck,
            "full checks: `lint.sh`: failed (exit 1)",
            Some("== lint.sh ==\nlegacy warning in old.rs\n"),
        );
        assert!(matches!(
            compare_failure_to_baseline(&base, &same),
            BaselineMatch::Inherited { .. }
        ));

        let changed = extract_failure_signature(
            &ProofKind::FullCheck,
            "full checks: `lint.sh`: failed (exit 1)",
            Some("== lint.sh ==\nlegacy warning in old.rs\nnew error in src/t1.rs\n"),
        );
        assert!(matches!(
            compare_failure_to_baseline(&base, &changed),
            BaselineMatch::New { .. }
        ));
    }
}
