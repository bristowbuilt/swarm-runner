//! Baseline check state, failure fingerprinting, and honest comparison against recorded
//! pre-existing baseline failures. Pure string/set logic only (no I/O).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::baseline_parse::{
    MAX_SIGNATURE_LINES, extract_failed_commands, has_truncation_marker, parse_command_output,
};
use crate::gates::ProofKind;

/// `DecisionCard::gate_id` on a red-baseline pause card (distinguishes it from an
/// environment-fault card where the check could not run at all).
pub const BASELINE_RED_GATE_ID: &str = "baseline_red";

/// `DecisionCard::gate_id` on a baseline check environment-fault card (the check could not run
/// on this machine; cannot proceed with known failures or waive).
pub const BASELINE_FAULT_GATE_ID: &str = "baseline_fault";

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

/// One failing command or jig's unclipped output, fed into [`build_failure_signature`].
#[derive(Debug, Clone, Copy)]
pub struct CommandFailure<'a> {
    pub label: &'a str,
    pub output: &'a str,
    pub truncated: bool,
    /// Authenticated structured failure report emitted out-of-band by a built-in jig.
    /// Untrusted command output and repo-configured `[checks]` must always pass `None`.
    pub structured_report: Option<&'a str>,
}

/// Fingerprint of a check failure for honest comparison between the untouched base commit
/// and a later final check on the run's changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureSignature {
    pub kind: ProofKind,
    /// Labels of failing commands/jigs, sorted and deduplicated.
    #[serde(default)]
    pub failed_commands: Vec<String>,
    /// Failing sub-stages (e.g. `rust:fmt`, `rust:clippy`, `rust:test`) emitted structurally
    /// by built-in jigs or detected on unparsed test failures, sorted and deduplicated.
    #[serde(default)]
    pub failed_stages: Vec<String>,
    /// Failing test names parsed from structured jig reports or standard test runner output,
    /// sorted and deduplicated.
    #[serde(default)]
    pub failed_tests: Vec<String>,
    /// Non-empty trimmed lines of non-test failing output (or residual non-boilerplate output
    /// alongside test failures) so a changed or additional error is never excused as inherited.
    #[serde(default)]
    pub output_lines: Vec<String>,
    /// True when output was truncated or exceeded comparison bounds; a truncated comparison
    /// never matches as [`BaselineMatch::Inherited`].
    #[serde(default)]
    pub truncated: bool,
    /// True when a test stage could not be parsed cleanly against the runner's reported failed
    /// count; an unparsed comparison never matches as [`BaselineMatch::Inherited`].
    #[serde(default)]
    pub unparsed: bool,
}

impl FailureSignature {
    /// Merges `other` (e.g. configured `[checks]` failures) into `self` (e.g. jig failures).
    pub fn merge(&mut self, other: Self) {
        self.truncated |= other.truncated;
        self.unparsed |= other.unparsed;
        merge_sorted(&mut self.failed_commands, other.failed_commands);
        merge_sorted(&mut self.failed_stages, other.failed_stages);
        merge_sorted(&mut self.failed_tests, other.failed_tests);
        let mut lines: BTreeSet<String> = self.output_lines.iter().cloned().collect();
        for line in other.output_lines {
            if lines.contains(&line) {
                continue;
            }
            if lines.len() >= MAX_SIGNATURE_LINES {
                self.truncated = true;
                break;
            }
            lines.insert(line);
        }
        self.output_lines = lines.into_iter().collect();
    }
}

fn merge_sorted(target: &mut Vec<String>, incoming: Vec<String>) {
    let mut set: BTreeSet<String> = target.drain(..).collect();
    set.extend(incoming);
    *target = set.into_iter().collect();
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
    /// Same check and positive match of the whole recorded baseline failure(s).
    Inherited { detail: String },
    /// New failure(s), or cannot honestly confirm the whole failure matches the baseline.
    New { reason: String },
}

/// Builds a [`FailureSignature`] directly from each failing command/jig's unclipped output
/// before display excerpts are clipped.
pub fn build_failure_signature(
    kind: &ProofKind,
    failures: &[CommandFailure<'_>],
) -> FailureSignature {
    let mut commands = BTreeSet::new();
    let mut stages = BTreeSet::new();
    let mut tests = BTreeSet::new();
    let mut lines = BTreeSet::new();
    let mut truncated = false;
    let mut unparsed = false;

    for failure in failures {
        let label = failure.label.trim();
        if !label.is_empty() {
            commands.insert(label.to_owned());
        }
        let parsed = parse_command_output(
            label,
            failure.output,
            failure.truncated,
            failure.structured_report,
        );
        truncated |= parsed.truncated;
        unparsed |= parsed.unparsed;
        stages.extend(parsed.stages);
        tests.extend(parsed.tests);
        for line in parsed.lines {
            if lines.contains(&line) {
                continue;
            }
            if lines.len() >= MAX_SIGNATURE_LINES {
                truncated = true;
                break;
            }
            lines.insert(line);
        }
    }
    FailureSignature {
        kind: kind.clone(),
        failed_commands: commands.into_iter().collect(),
        failed_stages: stages.into_iter().collect(),
        failed_tests: tests.into_iter().collect(),
        output_lines: lines.into_iter().collect(),
        truncated,
        unparsed,
    }
}

/// Builds a [`FailureSignature`] from a check's kind, summary, and captured output (fallback
/// when the check runner did not attach a pre-computed signature).
pub fn extract_failure_signature(
    kind: &ProofKind,
    summary: &str,
    output: Option<&str>,
) -> FailureSignature {
    let failed_commands = extract_failed_commands(summary);
    let text = output.unwrap_or("");
    let sections = split_output_sections(text);
    if !sections.is_empty() {
        let failures: Vec<CommandFailure<'_>> = sections
            .iter()
            .map(|(label, body)| CommandFailure {
                label,
                output: body,
                truncated: has_truncation_marker(body),
                structured_report: None,
            })
            .collect();
        let mut sig = build_failure_signature(kind, &failures);
        merge_sorted(&mut sig.failed_commands, failed_commands);
        return sig;
    }
    let label = if failed_commands.len() == 1 {
        failed_commands[0].as_str()
    } else {
        ""
    };
    let parsed = parse_command_output(label, text, false, None);
    FailureSignature {
        kind: kind.clone(),
        failed_commands,
        failed_stages: parsed.stages.into_iter().collect(),
        failed_tests: parsed.tests.into_iter().collect(),
        output_lines: parsed.lines.into_iter().collect(),
        truncated: parsed.truncated,
        unparsed: parsed.unparsed,
    }
}

fn split_output_sections(text: &str) -> Vec<(String, String)> {
    let mut sections: Vec<(String, String)> = Vec::new();
    let mut current: Option<(String, String)> = None;
    for raw in text.lines() {
        let trimmed = raw.trim();
        if let Some(rest) = trimmed.strip_prefix("== ")
            && let Some(label) = rest.strip_suffix(" ==")
            && !label.trim().is_empty()
        {
            if let Some(prev) = current.take() {
                sections.push(prev);
            }
            current = Some((label.trim().to_owned(), String::new()));
            continue;
        }
        if let Some((_, body)) = &mut current {
            body.push_str(raw);
            body.push('\n');
        }
    }
    if let Some(prev) = current {
        sections.push(prev);
    }
    sections
}

/// Compares `current` against the owner-acknowledged `known` baseline failures.
///
/// Fails closed: returns [`BaselineMatch::Inherited`] only on a positive match of the whole
/// failure (not truncated, same check kind, no new failing command, no new failing stage,
/// matching failing test set, and no new non-test/residual output lines).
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
    if current.truncated || matching.iter().any(|s| s.truncated) {
        return BaselineMatch::New {
            reason: "check output was truncated; cannot confirm failure is inherited, treating as \
                     new"
            .to_owned(),
        };
    }
    if current.unparsed || matching.iter().any(|s| s.unparsed) {
        return BaselineMatch::New {
            reason: "test failure output could not be parsed cleanly; cannot confirm failure is \
                     inherited, treating as new"
                .to_owned(),
        };
    }
    if current.failed_commands.is_empty()
        && current.failed_stages.is_empty()
        && current.failed_tests.is_empty()
        && current.output_lines.is_empty()
    {
        return BaselineMatch::New {
            reason: "cannot identify failing command, stage, or output to compare with baseline; \
                     treating as new"
                .to_owned(),
        };
    }
    if let Some(reason) = check_subset(
        &matching,
        |s| &s.failed_commands,
        &current.failed_commands,
        "command(s)",
    ) {
        return BaselineMatch::New { reason };
    }
    if let Some(reason) = check_subset(
        &matching,
        |s| &s.failed_stages,
        &current.failed_stages,
        "stage(s)",
    ) {
        return BaselineMatch::New { reason };
    }
    if let Some(reason) = compare_tests(&matching, current) {
        return BaselineMatch::New { reason };
    }
    if let Some(reason) = compare_residual_lines(&matching, current) {
        return BaselineMatch::New { reason };
    }
    let detail = if !current.failed_tests.is_empty() {
        format!(
            "inherited from baseline (same failing test(s): {})",
            current.failed_tests.join(", ")
        )
    } else if !current.failed_stages.is_empty() {
        format!(
            "inherited from baseline (same failing stage(s): {})",
            current.failed_stages.join(", ")
        )
    } else if !current.failed_commands.is_empty() {
        format!(
            "inherited from baseline (same failing command(s): {})",
            current.failed_commands.join(", ")
        )
    } else {
        "inherited from baseline (same failure output)".to_owned()
    };
    BaselineMatch::Inherited { detail }
}

fn check_subset<F>(
    matching: &[&FailureSignature],
    pick: F,
    current: &[String],
    what: &str,
) -> Option<String>
where
    F: Fn(&FailureSignature) -> &[String],
{
    let base: BTreeSet<&str> = matching
        .iter()
        .flat_map(|s| pick(s).iter().map(String::as_str))
        .collect();
    let new_items: Vec<&str> = current
        .iter()
        .map(String::as_str)
        .filter(|item| !base.contains(item))
        .collect();
    if !new_items.is_empty() {
        return Some(format!(
            "new failing {what} not in baseline: {}",
            new_items.join(", ")
        ));
    }
    if !base.is_empty() && current.is_empty() {
        return Some(format!(
            "cannot match baseline failing {what} (current failure reported none); treating as new"
        ));
    }
    None
}

fn compare_tests(matching: &[&FailureSignature], current: &FailureSignature) -> Option<String> {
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
            (!new_tests.is_empty()).then(|| {
                format!(
                    "new failing test(s) not in baseline: {}",
                    new_tests.join(", ")
                )
            })
        }
        (false, true) => Some(
            "cannot match against baseline test failures (current failure has no parsed failing \
             test names; treating as new)"
                .to_owned(),
        ),
        (true, false) => Some(format!(
            "current check reports failing test(s) ({}) not recorded in baseline; treating as new",
            current.failed_tests.join(", ")
        )),
        (true, true) => None,
    }
}

fn compare_residual_lines(
    matching: &[&FailureSignature],
    current: &FailureSignature,
) -> Option<String> {
    let base_lines: BTreeSet<&str> = matching
        .iter()
        .flat_map(|s| s.output_lines.iter().map(String::as_str))
        .collect();
    let has_extra = current
        .output_lines
        .iter()
        .any(|line| !base_lines.contains(line.as_str()));
    if has_extra {
        return Some(
            "failing output contains new or changed error(s) not in baseline; treating as new"
                .to_owned(),
        );
    }
    // Non-test failures must have positive output lines to compare (never match an opaque fail).
    if current.failed_tests.is_empty() && current.output_lines.is_empty() {
        return Some(
            "cannot confirm non-test failure matches baseline (no comparable output); treating as \
             new"
            .to_owned(),
        );
    }
    if current.output_lines.is_empty() && !base_lines.is_empty() && current.failed_tests.is_empty()
    {
        return Some(
            "failing output differs from recorded baseline; cannot confirm inherited, treating as \
             new"
            .to_owned(),
        );
    }
    None
}
