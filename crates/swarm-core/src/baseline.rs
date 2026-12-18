//! Baseline check state, structured jig failure fingerprints, and exact fail-closed comparison
//! against recorded pre-existing baseline failures. Pure logic only (no I/O, no raw output
//! scraping).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::gates::ProofKind;

/// Maximum `detail:` lines kept in a [`FailureSignature`]. Exceeding this marks `truncated = true`
/// so comparison fails closed as `New`.
const MAX_SIGNATURE_LINES: usize = 200;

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

/// One failing check or jig fed into [`build_failure_signature`].
#[derive(Debug, Clone, Copy)]
pub struct CommandFailure<'a> {
    pub label: &'a str,
    pub truncated: bool,
    /// Structured failure report emitted by a built-in jig. Custom `[checks]` commands,
    /// non-structured jigs, and missing reports must pass `None` (always treated as unparsed).
    pub structured_report: Option<&'a str>,
}

/// Fingerprint of a check failure built solely from built-in jig structured reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureSignature {
    pub kind: ProofKind,
    /// Labels of failing commands/jigs, sorted and deduplicated.
    #[serde(default)]
    pub failed_commands: Vec<String>,
    /// Failing sub-stages (e.g. `rust:fmt`, `rust:clippy`, `rust:test`) emitted by built-in jigs.
    #[serde(default)]
    pub failed_stages: Vec<String>,
    /// Failing test names emitted by built-in jigs under the exact-count rule.
    #[serde(default)]
    pub failed_tests: Vec<String>,
    /// Non-empty trimmed `detail:` lines emitted by built-in jigs (compile/lint/typecheck output).
    #[serde(default)]
    pub output_lines: Vec<String>,
    /// True when output or report exceeded bounds; never matches as [`BaselineMatch::Inherited`].
    #[serde(default)]
    pub truncated: bool,
    /// True when any failing check lacked a complete structured jig report; never matches as
    /// [`BaselineMatch::Inherited`].
    #[serde(default)]
    pub unparsed: bool,
}

impl FailureSignature {
    /// Fail-closed signature for a failure without a structured built-in jig report.
    pub fn unparsed(kind: ProofKind) -> Self {
        Self {
            kind,
            failed_commands: Vec::new(),
            failed_stages: Vec::new(),
            failed_tests: Vec::new(),
            output_lines: Vec::new(),
            truncated: false,
            unparsed: true,
        }
    }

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
    /// Same check and exact positive match of the recorded built-in jig report.
    Inherited { detail: String },
    /// New failure(s), or cannot honestly confirm an exact structured match with the baseline.
    New { reason: String },
}

/// Builds a [`FailureSignature`] strictly from built-in jigs' structured failure reports.
/// Any failure without a valid structured report marks `unparsed = true` (fail closed as `New`).
pub fn build_failure_signature(
    kind: &ProofKind,
    failures: &[CommandFailure<'_>],
) -> FailureSignature {
    if failures.is_empty() {
        return FailureSignature::unparsed(kind.clone());
    }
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
        truncated |= failure.truncated;
        let Some(body) = failure.structured_report else {
            unparsed = true;
            continue;
        };
        parse_structured_report(
            label,
            body,
            &mut stages,
            &mut tests,
            &mut lines,
            &mut truncated,
            &mut unparsed,
        );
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

fn parse_structured_report(
    label: &str,
    body: &str,
    stages: &mut BTreeSet<String>,
    tests: &mut BTreeSet<String>,
    lines: &mut BTreeSet<String>,
    truncated: &mut bool,
    unparsed: &mut bool,
) {
    let mut saw_any = false;
    for raw in body.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(stage) = line.strip_prefix("stage:").map(str::trim)
            && !stage.is_empty()
        {
            if stage == "unparsed_test_failure"
                || stage.ends_with(":unparsed_test_failure")
                || stage.ends_with(":test_unparsed")
            {
                *unparsed = true;
            }
            stages.insert(stage.to_owned());
            saw_any = true;
        } else if let Some(test) = line.strip_prefix("test:").map(str::trim)
            && !test.is_empty()
        {
            tests.insert(test.to_owned());
            saw_any = true;
        } else if let Some(detail) = line.strip_prefix("detail:").map(str::trim)
            && !detail.is_empty()
        {
            let entry = if label.is_empty() {
                detail.to_owned()
            } else {
                format!("[{label}] {detail}")
            };
            if !lines.contains(&entry) {
                if lines.len() >= MAX_SIGNATURE_LINES {
                    *truncated = true;
                } else {
                    lines.insert(entry);
                }
            }
            saw_any = true;
        } else if line == "unparsed:1" {
            *unparsed = true;
            saw_any = true;
        } else if line == "truncated:1" {
            *truncated = true;
            saw_any = true;
        } else {
            // Malformed or unknown line in structured report fails closed.
            *unparsed = true;
        }
    }
    if !saw_any {
        *unparsed = true;
    }
}

/// Compares `current` against the owner-acknowledged `known` baseline failures.
///
/// Fails closed: returns [`BaselineMatch::Inherited`] only when neither side is truncated or
/// unparsed and `current`'s built-in jig report matches a recorded baseline report exactly
/// (same commands, stages, failing test names, and detail lines).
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
            reason: "failure has no complete structured jig report; cannot confirm failure is \
                     inherited, treating as new"
                .to_owned(),
        };
    }
    if current.failed_stages.is_empty()
        && current.failed_tests.is_empty()
        && current.output_lines.is_empty()
    {
        return BaselineMatch::New {
            reason: "cannot identify failing stage, test, or detail to compare with baseline; \
                     treating as new"
                .to_owned(),
        };
    }
    if matching.iter().any(|base| {
        base.failed_commands == current.failed_commands
            && base.failed_stages == current.failed_stages
            && base.failed_tests == current.failed_tests
            && base.output_lines == current.output_lines
    }) {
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
        } else {
            "inherited from baseline (same failure report)".to_owned()
        };
        return BaselineMatch::Inherited { detail };
    }
    BaselineMatch::New {
        reason: describe_difference(&matching, current),
    }
}

fn describe_difference(matching: &[&FailureSignature], current: &FailureSignature) -> String {
    let new_stages: Vec<&str> = current
        .failed_stages
        .iter()
        .map(String::as_str)
        .filter(|s| {
            !matching
                .iter()
                .any(|b| b.failed_stages.iter().any(|x| x == s))
        })
        .collect();
    if !new_stages.is_empty() {
        return format!(
            "new failing stage(s) not in baseline: {}",
            new_stages.join(", ")
        );
    }
    let new_tests: Vec<&str> = current
        .failed_tests
        .iter()
        .map(String::as_str)
        .filter(|t| {
            !matching
                .iter()
                .any(|b| b.failed_tests.iter().any(|x| x == t))
        })
        .collect();
    if !new_tests.is_empty() {
        return format!(
            "new failing test(s) not in baseline: {}",
            new_tests.join(", ")
        );
    }
    "failure report differs from recorded baseline; treating as new".to_owned()
}
