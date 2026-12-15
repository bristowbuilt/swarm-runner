//! Mechanical swarm completion gate facade backed by [`crate::core::verification`].
//!
//! Strictly 100% pure: zero filesystem, subprocess, network, async runtime, or adapter imports.

use serde::{Deserialize, Serialize};

use crate::core::pdd::PddSpec;
pub use crate::core::verification::{
    BuilderTip, CompletionGateContext, CompletionGateResult, GateBlocker, GateCheckView,
    MIN_GATE_OVERRIDE_LEN, Obligation, ObligationStatus, ProofDetail, ProofKind, ProofRecord,
    QaSignOff, ReviewFinding, SafetyProof, TicketGateStatus, UI_PROFILE_DOMAINS,
    VerificationLedger, VisualWaiver, approved_commits, compute_obligations, evaluate_obligations,
    has_passing_step4_proof, has_ui_profile, is_independent_qa_role, is_ui_file, is_ui_profile,
    latest_word, signoff_advisory_warning, standing_whole_run_safety_proofs,
    validate_safety_proofs, validate_visual_waiver,
};

/// Evaluates whether the coordinator may legally close a swarm with terminal `[done]`.
pub fn evaluate_completion_gate(ctx: &CompletionGateContext<'_>) -> CompletionGateResult {
    let mut result = evaluate_obligations(ctx);
    apply_council_gate(ctx, &mut result);
    result
}

/// What `@coordinator` can do about a blocking council decision; an override reason is not one.
const COUNCIL_REMEDIATION_HINT: &str = "override_gate_reason does not pass the council gate. Next: \
council_submit{stage:\"start\"} to start the council (or restart after HEAD advances), \
council_submit{stage:\"start_fix_round\"} after landing a fix with a regression test for surviving P0/P1 findings, \
council_submit{stage:\"downgrade\"} with owner approval to fall back to a single reviewer, or escalate \
the surviving P0/P1 findings to the owner.";

/// Adds the council's check and, for a blocking decision, its blocker.
///
/// A blocking council decision (`pending`, `trigger_remediation`, `escalate_to_owner`,
/// `blocked_hard_gates`) ignores `override_reason`: the result is not passed and not overridden,
/// and records no override reason, whatever the other gates say. The blocker's detail sends
/// `@coordinator` to `council_submit` with `stage:"start"`, `stage:"start_fix_round"` or
/// `stage:"downgrade"`, or to escalate surviving P0/P1 findings to the owner. With no council
/// decision or `allow_done`, `override_reason` keeps passing the other gates.
fn apply_council_gate(ctx: &CompletionGateContext<'_>, result: &mut CompletionGateResult) {
    use crate::core::council::CouncilGateDecision;

    let Some(decision) = ctx.council_gate else {
        return;
    };

    let (check, blocker) = council_gate_check_and_blocker(decision);
    result.checks.push(check);
    let Some(mut blocker) = blocker else {
        return;
    };

    if matches!(decision, CouncilGateDecision::AllowDone { .. }) {
        result.blockers.push(blocker);
        if let Some(reason) = ctx
            .override_reason
            .map(str::trim)
            .filter(|r| r.chars().count() >= MIN_GATE_OVERRIDE_LEN)
        {
            result.passed = true;
            result.overridden = true;
            result.override_reason = Some(reason.to_owned());
        } else {
            result.passed = false;
            result.overridden = false;
            result.override_reason = None;
        }
        return;
    }

    blocker.detail = format!("{} {COUNCIL_REMEDIATION_HINT}", blocker.detail);
    result.blockers.push(blocker);
    result.passed = false;
    result.overridden = false;
    result.override_reason = None;
}

fn council_gate_check_and_blocker(
    decision: &crate::core::council::CouncilGateDecision,
) -> (GateCheckView, Option<GateBlocker>) {
    use crate::core::council::CouncilGateDecision;

    let make = |status: &str, detail: String, blocker: Option<(&str, &str)>| {
        let check = GateCheckView {
            id: "council".to_owned(),
            label: "2-Judge Blind Council".to_owned(),
            status: status.to_owned(),
            detail: detail.clone(),
        };
        let gate_blocker = blocker.map(|(code, title)| GateBlocker {
            code: code.to_owned(),
            title: title.to_owned(),
            detail,
        });
        (check, gate_blocker)
    };

    match decision {
        CouncilGateDecision::AllowDone {
            panel_mean,
            hard_gates_passed: true,
        } => make(
            "pass",
            format!(
                "2-judge blind council passed with 0 surviving P0/P1 findings (mean {panel_mean:.1}/100)."
            ),
            None,
        ),
        CouncilGateDecision::AllowDone {
            hard_gates_passed: false,
            ..
        } => make(
            "pending",
            "2-judge blind council requires Hard Gates to pass on HEAD before closing.".to_owned(),
            Some((
                "council_hard_gates_required",
                "Council blocked by failing Hard Gates",
            )),
        ),
        CouncilGateDecision::Pending { reason } => make(
            "pending",
            reason.clone(),
            Some((
                "council_pending",
                "2-judge blind council evaluation incomplete",
            )),
        ),
        CouncilGateDecision::BlockedHardGates { reason } => make(
            "pending",
            reason.clone(),
            Some((
                "council_hard_gates_required",
                "Council blocked by failing Hard Gates",
            )),
        ),
        CouncilGateDecision::TriggerRemediation {
            fix_round,
            surviving_findings,
            raising_judges,
        } => make(
            "pending",
            format!(
                "{} surviving P0/P1 finding(s) require bounded Fix Round {fix_round} and targeted fix_verify from [{}].",
                surviving_findings.len(),
                raising_judges.join(", ")
            ),
            Some((
                "council_remediation_required",
                "Council remediation required for surviving P0/P1 findings",
            )),
        ),
        CouncilGateDecision::EscalateToOwner { reason, .. } => make(
            "pending",
            reason.clone(),
            Some((
                "council_escalate_to_owner",
                "Council remediation budget exhausted; escalate to owner",
            )),
        ),
    }
}

/// Classification of running a PDD spec `build_command` or `test_command`.
///
/// Separates genuine test/build failures (`TestFailed`) from non-runnable commands
/// (`CommandNotRunnable`, such as exit `126`/`127`/`9009` or Windows `cmd.exe`
/// command-not-recognized output) so missing tools or typos never pass `lock_spec`
/// as proof that tests fail against outlines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpecCommandOutcome {
    /// Command ran and exited with status `0`.
    Passed,
    /// Command ran and exited non-zero (or was terminated by a signal) without indicating
    /// a missing or non-runnable command.
    TestFailed,
    /// Command could not execute (exit 126/127/9009 or Windows `cmd.exe` not-recognized output).
    CommandNotRunnable { code: Option<i32>, reason: String },
}

/// Classifies the outcome of a PDD spec test command from its exit code (`None` on signal
/// termination; real spawn `Err` is handled before calling this function) and combined
/// stdout/stderr tail: as [`classify_command_exit`], and a non-zero run that executed no test
/// (a compile, syntax or import error, no test collected, a summary counting no test, or a
/// pytest exit `2`/`4`/`5` with pytest's own output) is `CommandNotRunnable` too.
pub fn classify_command_outcome(exit_code: Option<i32>, output_tail: &str) -> SpecCommandOutcome {
    match (classify_command_exit(exit_code, output_tail), exit_code) {
        (SpecCommandOutcome::TestFailed, Some(code)) => match no_test_ran(code, output_tail) {
            Some(reason) => SpecCommandOutcome::CommandNotRunnable {
                code: Some(code),
                reason,
            },
            None => SpecCommandOutcome::TestFailed,
        },
        (outcome, _) => outcome,
    }
}

/// Output that shows a test command stopped before any test ran, and what it means.
const NO_TEST_MARKERS: &[(&str, &str)] = &[
    ("error[E", "the code does not compile"),
    ("could not compile", "the code does not compile"),
    ("SyntaxError", "a syntax error"),
    ("IndentationError", "a syntax error"),
    ("ModuleNotFoundError", "a module could not be imported"),
    ("ImportError", "a module could not be imported"),
    ("Cannot find module", "a module could not be found"),
    ("No test files found", "no test file was found"),
    ("No tests found", "no test was found"),
    ("running 0 tests", "no test was run"),
    ("collected 0 items", "no test was collected"),
    ("no tests ran", "no test was run"),
];

/// Why a run that exited `code` with `output` executed no test, or `None` when tests ran (a
/// summary counts at least one) or nothing says otherwise.
fn no_test_ran(code: i32, output: &str) -> Option<String> {
    if let Some(summary) = parse_spec_test_summary(output) {
        return (summary.passed + summary.failed == 0)
            .then(|| format!("the {} summary counts no test that ran", summary.framework));
    }
    if let Some((_, why)) = NO_TEST_MARKERS.iter().find(|(m, _)| output.contains(m)) {
        return Some(format!("{why}, so no test ran"));
    }
    let pytest = output.contains("pytest") || output.contains("test session starts");
    (pytest && matches!(code, 2 | 4 | 5))
        .then(|| format!("pytest exited {code}: interrupted, usage error or no test collected"))
}

/// Classifies a command from its exit code alone (`126`/`127`/`9009`, or Windows `cmd.exe`
/// command-not-recognized output, cannot run); every other non-zero exit is `TestFailed`. For
/// commands that are not test runs: builds, lints and jig steps.
pub fn classify_command_exit(exit_code: Option<i32>, output_tail: &str) -> SpecCommandOutcome {
    match exit_code {
        Some(0) => SpecCommandOutcome::Passed,
        None => SpecCommandOutcome::TestFailed,
        Some(126) => SpecCommandOutcome::CommandNotRunnable {
            code: Some(126),
            reason: "command is not executable (exit 126)".to_owned(),
        },
        Some(127) => SpecCommandOutcome::CommandNotRunnable {
            code: Some(127),
            reason: "command not found (exit 127)".to_owned(),
        },
        Some(9009) => SpecCommandOutcome::CommandNotRunnable {
            code: Some(9009),
            reason: "command not recognized by cmd.exe (exit 9009)".to_owned(),
        },
        Some(code) => {
            if output_tail
                .to_ascii_lowercase()
                .contains("is not recognized as an internal or external command")
            {
                SpecCommandOutcome::CommandNotRunnable {
                    code: Some(code),
                    reason: format!("cmd.exe reported command not recognized (exit {code})"),
                }
            } else {
                SpecCommandOutcome::TestFailed
            }
        }
    }
}

/// Counts read from a test command's own summary line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecTestSummary {
    pub passed: u32,
    pub failed: u32,
    /// Tests the runner skipped or ignored.
    pub ignored: u32,
    /// The runner whose summary was read: `rust`, `nextest`, `pytest`, `jest`, `vitest` or
    /// `swift`.
    pub framework: String,
}

/// Reads the pass/fail counts a test runner printed in `output`; `None` when no summary line is
/// found. Understands:
/// - Rust: `test result: FAILED. 3 passed; 2 failed; 1 ignored; ...` (and `ok.`), summed over
///   every such line, because `cargo test` prints one per target;
/// - nextest: `Summary [ 0.5s] 5 tests run: 3 passed, 2 failed, 1 skipped`;
/// - pytest: `=== 2 failed, 3 passed, 1 skipped in 0.12s ===`, with any part absent;
/// - Jest: `Tests: 2 failed, 1 skipped, 3 passed, 6 total`; Vitest: `Tests 2 failed | 3 passed (5)`;
/// - Swift: `Executed 5 tests, with 2 failures (0 unexpected) in ...`, taking the last such line,
///   which is the total.
pub fn parse_spec_test_summary(output: &str) -> Option<SpecTestSummary> {
    let lines: Vec<&str> = output.lines().map(str::trim).collect();
    // Rust: one `test result:` line per target, summed.
    let rust: Vec<SpecTestSummary> = lines
        .iter()
        .filter_map(|l| l.split_once("test result:"))
        .filter_map(|(_, rest)| rest.split_once('.'))
        .filter_map(|(_, counts)| tally(&count_pairs(counts, ';'), "rust"))
        .collect();
    if let Some(first) = rust.first() {
        return Some(rust.iter().skip(1).fold(first.clone(), |mut sum, s| {
            sum.passed += s.passed;
            sum.failed += s.failed;
            sum.ignored += s.ignored;
            sum
        }));
    }
    let last =
        |parse: &dyn Fn(&str) -> Option<SpecTestSummary>| lines.iter().rev().find_map(|l| parse(l));
    last(&|l| {
        let (_, counts) = l.strip_prefix("Summary [")?.split_once(" run:")?;
        tally(&count_pairs(counts, ','), "nextest")
    })
    .or_else(|| last(&|l| tally(&count_pairs(l.strip_prefix("Tests:")?, ','), "jest")))
    .or_else(|| {
        last(&|l| {
            let counts = l.strip_prefix("Tests ")?.split('(').next()?;
            tally(&count_pairs(counts, '|'), "vitest")
        })
    })
    .or_else(|| last(&pytest_summary))
    .or_else(
        || match (last(&swift_testing_summary), last(&swift_summary)) {
            (Some(st), Some(xc)) => Some(SpecTestSummary {
                passed: st.passed + xc.passed,
                failed: st.failed + xc.failed,
                ignored: st.ignored + xc.ignored,
                framework: "swift".to_owned(),
            }),
            (Some(st), None) => Some(st),
            (None, Some(xc)) => Some(xc),
            (None, None) => None,
        },
    )
}

/// `N word` pairs of `text` split on `sep`; parts that are not one are skipped.
fn count_pairs(text: &str, sep: char) -> Vec<(u32, &str)> {
    text.split(sep)
        .filter_map(|part| {
            let mut words = part.split_whitespace();
            let n = words.next()?.parse().ok()?;
            Some((n, words.next()?))
        })
        .collect()
}

/// The summary of `pairs`; `None` when none of them counts passed, failed or skipped tests.
fn tally(pairs: &[(u32, &str)], framework: &str) -> Option<SpecTestSummary> {
    let mut sum = SpecTestSummary {
        passed: 0,
        failed: 0,
        ignored: 0,
        framework: framework.to_owned(),
    };
    let mut counted = false;
    for &(n, word) in pairs {
        let slot = match word {
            "passed" => &mut sum.passed,
            "failed" => &mut sum.failed,
            "ignored" | "skipped" => &mut sum.ignored,
            _ => continue,
        };
        *slot += n;
        counted = true;
    }
    counted.then_some(sum)
}

/// pytest's closing line, `=== 2 failed, 3 passed in 0.12s ===` (or the same without the rule
/// in `-q` mode): every part before ` in <seconds>s` must be a count.
fn pytest_summary(line: &str) -> Option<SpecTestSummary> {
    let (counts, secs) = line.trim_matches('=').trim().rsplit_once(" in ")?;
    let secs = secs.strip_suffix('s')?;
    if secs.parse::<f64>().is_err() {
        return None;
    }
    let pairs = count_pairs(counts, ',');
    if pairs.len() != counts.split(',').count() {
        return None;
    }
    tally(&pairs, "pytest")
}

/// Swift Testing's `✘ Test run with 3 tests in 1 suite failed after 0.002 seconds with 1 issue.`
/// (or `✔ Test run with 3 tests in 1 suite passed after ...`). Checked before `XCTest`'s
/// `Executed 0 tests, with 0 failures` fallback so pure Swift Testing packages never appear
/// runnable with 0 tests.
fn swift_testing_summary(line: &str) -> Option<SpecTestSummary> {
    let (_, rest) = line.split_once("Test run with ")?;
    let mut words = rest.split_whitespace();
    let total: u32 = words.next()?.parse().ok()?;
    let unit = words.next()?;
    if unit != "test" && unit != "tests" {
        return None;
    }
    if rest.contains(" passed") {
        return Some(SpecTestSummary {
            passed: total,
            failed: 0,
            ignored: 0,
            framework: "swift".to_owned(),
        });
    }
    if !rest.contains(" failed") {
        return None;
    }
    let issues = rest
        .rsplit_once(" with ")
        .and_then(|(_, tail)| {
            let mut w = tail.split_whitespace();
            let n: u32 = w.next()?.parse().ok()?;
            let kind = w.next()?.trim_end_matches('.');
            (kind == "issue" || kind == "issues").then_some(n)
        })
        .unwrap_or(1);
    let failed = if total > 0 {
        issues.min(total).max(1)
    } else {
        issues.max(1)
    };
    Some(SpecTestSummary {
        passed: total.saturating_sub(failed),
        failed,
        ignored: 0,
        framework: "swift".to_owned(),
    })
}

/// `XCTest`'s `Executed 5 tests, with 2 failures (0 unexpected) in ...`.
fn swift_summary(line: &str) -> Option<SpecTestSummary> {
    let rest = line.strip_prefix("Executed ")?;
    let executed: u32 = rest.split_whitespace().next()?.parse().ok()?;
    let (_, after) = rest.split_once(", with ")?;
    let failed: u32 = after.split_whitespace().next()?.parse().ok()?;
    Some(SpecTestSummary {
        passed: executed.saturating_sub(failed),
        failed,
        ignored: 0,
        framework: "swift".to_owned(),
    })
}

/// What `pdd{action:"lock_spec"}` returns: the locked spec, with its fields at the top level,
/// and the counts of the spec's failing test run when the runner printed a summary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpecLockReport {
    #[serde(flatten)]
    pub spec: PddSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_summary: Option<SpecTestSummary>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::check_mode::CheckMode;
    use crate::core::formal::FormalCheckRun;
    use crate::core::pdd::{InvariantSignOff, SignOffMode};
    use crate::core::types::{MemberName, ProofTier, RoleId, WorkflowMode};
    use crate::core::verify_pack::VerificationPackRun;

    fn member(name: &str) -> MemberName {
        MemberName::parse_any(name).unwrap_or_else(|_| unreachable!())
    }

    fn locked_spec(tier: ProofTier) -> PddSpec {
        let author = member("spec-author");
        let mut spec = PddSpec::new("s1".to_owned(), tier, author, Vec::new(), Vec::new());
        let sign_off = InvariantSignOff {
            mode: SignOffMode::Autonomous,
            approver: "reviewer".to_owned(),
            approved_at_utc: "2026-12-04T00:00:00Z".to_owned(),
        };
        assert_eq!(spec.record_sign_off(sign_off), Ok(()));
        assert_eq!(spec.lock("abc".to_owned()), Ok(()));
        spec
    }

    fn base_ctx<'a>(
        mode: WorkflowMode,
        tier: ProofTier,
        head: Option<&'a str>,
        specs: &'a [PddSpec],
        ledger: &'a VerificationLedger,
        packs: &'a [String],
    ) -> CompletionGateContext<'a> {
        CompletionGateContext {
            workflow_mode: mode,
            proof_tier: tier,
            current_head_sha: head,
            changed_files_count: 1,
            has_builders: true,
            builders: &[],
            tickets: &[],
            specs,
            ledger,
            frontend_ui_active: false,
            ui_files_changed: false,
            visual_waiver: None,
            formal_files_changed: false,
            override_reason: None,
            min_mutation_kill_rate: None,
            unreviewed_commits: &[],
            discovered_verification_packs: packs,
            bench_files_changed: false,
            benchmark_opt_in: false,
            discovered_benchmarks: &[],
            council_gate: None,
        }
    }

    fn step4_proof(exit_code: i32) -> SafetyProof {
        SafetyProof {
            surface: "completion gate".to_owned(),
            safety_fact: "rejects unverified closure".to_owned(),
            proof_step: 4,
            command: "cargo test completion".to_owned(),
            exit_code,
            observed: "all assertions passed".to_owned(),
        }
    }

    fn full_check_rec(head: &str, passed: bool) -> ProofRecord {
        ProofRecord {
            kind: ProofKind::FullCheck,
            commit_sha: Some(head.to_owned()),
            runner: member("qa"),
            runner_role: RoleId::Qa,
            passed,
            summary: "check".to_owned(),
            recorded_at_utc: "2026-12-09T00:00:00Z".to_owned(),
            detail: ProofDetail::FullCheck {
                mode: CheckMode::Full,
                clean_commit: true,
                on_repo_root: true,
            },
        }
    }

    fn spec_test_rec(spec_id: &str, head: &str, passed: bool) -> ProofRecord {
        ProofRecord {
            kind: ProofKind::SpecTests,
            commit_sha: Some(head.to_owned()),
            runner: member("qa"),
            runner_role: RoleId::Qa,
            passed,
            summary: "spec tests".to_owned(),
            recorded_at_utc: "2026-12-09T00:00:00Z".to_owned(),
            detail: ProofDetail::SpecTests {
                spec_id: spec_id.to_owned(),
                target_member: None,
                command: Some("cargo test".to_owned()),
            },
        }
    }

    fn blast_rec(head: &str, proofs: Vec<SafetyProof>) -> ProofRecord {
        let passed = has_passing_step4_proof(&proofs);
        ProofRecord {
            kind: ProofKind::BlastRadius,
            commit_sha: Some(head.to_owned()),
            runner: member("reviewer"),
            runner_role: RoleId::Reviewer,
            passed,
            summary: "blast radius".to_owned(),
            recorded_at_utc: "2026-12-09T00:00:00Z".to_owned(),
            detail: ProofDetail::BlastRadius { proofs },
        }
    }

    fn signoff_rec(
        verifier: &str,
        role: RoleId,
        builder: Option<&str>,
        head: &str,
        approved: bool,
    ) -> ProofRecord {
        ProofRecord {
            kind: ProofKind::ReviewSignOff,
            commit_sha: Some(head.to_owned()),
            runner: member(verifier),
            runner_role: role,
            passed: approved,
            summary: if approved {
                "verified"
            } else {
                "changes needed"
            }
            .to_owned(),
            recorded_at_utc: "2026-12-09T00:00:00Z".to_owned(),
            detail: ProofDetail::ReviewSignOff {
                builder: builder.map(member),
                ticket: None,
                evidence: String::new(),
                checks_run: Vec::new(),
            },
        }
    }

    #[test]
    fn validates_safety_proofs_helper() {
        assert!(validate_safety_proofs(&[step4_proof(0)]).is_ok());
        let mut bad_step = step4_proof(0);
        bad_step.proof_step = 5;
        assert!(validate_safety_proofs(&[bad_step]).is_err());
        let mut bad_field = step4_proof(0);
        bad_field.command = "   ".to_owned();
        assert!(validate_safety_proofs(&[bad_field]).is_err());
        assert!(!has_passing_step4_proof(&[step4_proof(1)]));
        assert!(has_passing_step4_proof(&[step4_proof(0)]));
    }

    #[test]
    fn enforces_step4_gate_even_for_single_ticket() {
        let specs = [locked_spec(ProofTier::Standard)];
        let builders = [BuilderTip {
            name: member("builder-1"),
            live: true,
            tip: Some("h1".to_owned()),
            merged: true,
        }];
        let tickets = [TicketGateStatus {
            id: "t1".to_owned(),
            has_builder: true,
            merged: true,
        }];
        let mut ledger = VerificationLedger::default();
        ledger.record(full_check_rec("h1", true));
        ledger.record(spec_test_rec("s1", "h1", true));
        ledger.record(signoff_rec(
            "reviewer",
            RoleId::Reviewer,
            Some("builder-1"),
            "h1",
            true,
        ));

        let mut ctx = base_ctx(
            WorkflowMode::Standard,
            ProofTier::Standard,
            Some("h1"),
            &specs,
            &ledger,
            &[],
        );
        ctx.builders = &builders;
        ctx.tickets = &tickets;

        let blocked = evaluate_completion_gate(&ctx);
        assert!(
            blocked
                .blockers
                .iter()
                .any(|b| b.code == "safety_proof_required"),
            "single-ticket Standard run must still enforce Step-4 blast-radius proof"
        );
        assert!(
            blocked
                .checks
                .iter()
                .any(|c| c.id == "qa_signoff" && c.status == "pass")
        );
        assert!(
            blocked
                .checks
                .iter()
                .any(|c| c.id == "safety_proofs" && c.status == "pending")
        );

        let qf = evaluate_completion_gate(&base_ctx(
            WorkflowMode::QuickFix,
            ProofTier::Standard,
            Some("h1"),
            &[],
            &ledger,
            &[],
        ));
        assert!(
            !qf.blockers
                .iter()
                .any(|b| b.code == "safety_proof_required")
        );

        let fast_tier = evaluate_completion_gate(&base_ctx(
            WorkflowMode::Standard,
            ProofTier::Fast,
            Some("h1"),
            &[],
            &ledger,
            &[],
        ));
        assert!(
            !fast_tier
                .blockers
                .iter()
                .any(|b| b.code == "safety_proof_required")
        );

        ledger.record(blast_rec("h1", vec![step4_proof(0)]));
        let mut ok_ctx = base_ctx(
            WorkflowMode::Standard,
            ProofTier::Standard,
            Some("h1"),
            &specs,
            &ledger,
            &[],
        );
        ok_ctx.builders = &builders;
        ok_ctx.tickets = &tickets;
        let ok = evaluate_completion_gate(&ok_ctx);
        assert!(ok.passed, "{ok:?}");
        assert!(
            ok.checks
                .iter()
                .any(|c| c.id == "safety_proofs" && c.status == "pass")
        );
    }

    #[test]
    fn preserves_standing_step4_proofs_until_whole_run_rejection() {
        let mut ledger = VerificationLedger::default();
        ledger.record(signoff_rec("reviewer", RoleId::Reviewer, None, "h1", true));
        ledger.record(blast_rec("h1", vec![step4_proof(0)]));
        ledger.record(signoff_rec(
            "fv-1",
            RoleId::FormalVerifier,
            None,
            "h1",
            true,
        ));

        let preserved = evaluate_completion_gate(&base_ctx(
            WorkflowMode::Standard,
            ProofTier::Formal,
            Some("h1"),
            &[],
            &ledger,
            &[],
        ));
        assert!(
            !preserved
                .blockers
                .iter()
                .any(|b| b.code == "safety_proof_required"),
            "subsequent whole_run approval without proofs must preserve earlier standing Step-4 proof"
        );

        ledger.record(signoff_rec("qa", RoleId::Qa, None, "h1", false));
        ledger.record(signoff_rec(
            "fv-1",
            RoleId::FormalVerifier,
            None,
            "h1",
            true,
        ));
        let reset = evaluate_completion_gate(&base_ctx(
            WorkflowMode::Standard,
            ProofTier::Standard,
            Some("h1"),
            &[],
            &ledger,
            &[],
        ));
        assert!(
            reset
                .blockers
                .iter()
                .any(|b| b.code == "safety_proof_required"),
            "rejection on HEAD must reset prior standing Step-4 proofs"
        );
    }

    #[test]
    fn enforces_verification_pack_and_orthogonal_formal_triggers() {
        let packs = vec!["api".to_owned()];
        let mut ledger = VerificationLedger::default();

        let no_packs = evaluate_completion_gate(&base_ctx(
            WorkflowMode::Standard,
            ProofTier::Standard,
            Some("h1"),
            &[],
            &ledger,
            &[],
        ));
        assert!(
            no_packs
                .checks
                .iter()
                .any(|c| c.id == "verification_packs" && c.status == "not_required")
        );
        assert!(
            !no_packs
                .blockers
                .iter()
                .any(|b| b.code == "formal_verification_required"),
            "untouched Standard run must NOT trigger FormalModel"
        );

        let mut formal_diff_ctx = base_ctx(
            WorkflowMode::Standard,
            ProofTier::Standard,
            Some("h1"),
            &[],
            &ledger,
            &[],
        );
        formal_diff_ctx.formal_files_changed = true;
        let formal_diff = evaluate_completion_gate(&formal_diff_ctx);
        assert!(
            formal_diff
                .blockers
                .iter()
                .any(|b| b.code == "formal_verification_required"),
            "Standard run touching .swarm/formal/** MUST trigger FormalModel"
        );

        let missing_pack = evaluate_completion_gate(&base_ctx(
            WorkflowMode::Standard,
            ProofTier::Standard,
            Some("h1"),
            &[],
            &ledger,
            &packs,
        ));
        assert!(
            missing_pack
                .blockers
                .iter()
                .any(|b| b.code == "verification_pack_required")
        );

        let pack_run = VerificationPackRun {
            pack_name: "api".to_owned(),
            target: "all".to_owned(),
            head_sha: Some("h1".to_owned()),
            passed: true,
            doctor_passed: true,
            teardown_clean: true,
            git_clean: true,
            leaked_processes: 0,
            evidence_dir: "out".to_owned(),
            features: Vec::new(),
            summary: "ok".to_owned(),
            recorded_at_utc: "2026-12-08T00:00:00Z".to_owned(),
            runner: Some("qa".to_owned()),
        };
        ledger.record(ProofRecord {
            kind: ProofKind::VerificationPack,
            commit_sha: Some("h1".to_owned()),
            runner: member("qa"),
            runner_role: RoleId::Qa,
            passed: true,
            summary: "ok".to_owned(),
            recorded_at_utc: "2026-12-08T00:00:00Z".to_owned(),
            detail: ProofDetail::VerificationPack { run: pack_run },
        });
        let pass_pack = evaluate_completion_gate(&base_ctx(
            WorkflowMode::Standard,
            ProofTier::Standard,
            Some("h1"),
            &[],
            &ledger,
            &packs,
        ));
        assert!(
            !pass_pack
                .blockers
                .iter()
                .any(|b| b.code == "verification_pack_required")
        );
        assert!(
            pass_pack
                .checks
                .iter()
                .any(|c| c.id == "verification_packs" && c.status == "pass")
        );
    }

    #[test]
    fn enforces_formal_gate_and_opt_in_mutation_gate() {
        let specs = [locked_spec(ProofTier::Standard)];
        let mut ledger = VerificationLedger::default();
        ledger.record(full_check_rec("h1", true));
        ledger.record(spec_test_rec("s1", "h1", true));
        ledger.record(blast_rec("h1", vec![step4_proof(0)]));
        ledger.record(signoff_rec("qa", RoleId::Qa, None, "h1", true));

        // Without mutation testing opt-in, no MutationCheck needed.
        let no_mut = evaluate_completion_gate(&base_ctx(
            WorkflowMode::Standard,
            ProofTier::Standard,
            Some("h1"),
            &specs,
            &ledger,
            &[],
        ));
        assert!(no_mut.passed, "{no_mut:?}");

        // With mutation testing opt-in, missing/below-threshold blocks; >= 90% passes.
        let mut with_mut = base_ctx(
            WorkflowMode::Standard,
            ProofTier::Standard,
            Some("h1"),
            &specs,
            &ledger,
            &[],
        );
        with_mut.min_mutation_kill_rate = ProofTier::Standard.min_mutation_kill_rate();
        assert!(
            evaluate_completion_gate(&with_mut)
                .blockers
                .iter()
                .any(|b| b.code == "mutation_check_required")
        );

        let mut_rec = |pct: u8| ProofRecord {
            kind: ProofKind::MutationCheck,
            commit_sha: Some("h1".to_owned()),
            runner: member("qa"),
            runner_role: RoleId::Qa,
            passed: pct >= 90,
            summary: format!("{pct}%"),
            recorded_at_utc: "2026-12-09T00:00:00Z".to_owned(),
            detail: ProofDetail::MutationCheck {
                spec_id: "s1".to_owned(),
                kill_rate_pct: pct,
            },
        };
        ledger.record(mut_rec(89));
        let mut with_mut_fail = base_ctx(
            WorkflowMode::Standard,
            ProofTier::Standard,
            Some("h1"),
            &specs,
            &ledger,
            &[],
        );
        with_mut_fail.min_mutation_kill_rate = ProofTier::Standard.min_mutation_kill_rate();
        assert!(
            evaluate_completion_gate(&with_mut_fail)
                .blockers
                .iter()
                .any(|b| b.code == "mutation_check_required")
        );
        ledger.record(mut_rec(90));
        let mut with_mut_ok = base_ctx(
            WorkflowMode::Standard,
            ProofTier::Standard,
            Some("h1"),
            &specs,
            &ledger,
            &[],
        );
        with_mut_ok.min_mutation_kill_rate = ProofTier::Standard.min_mutation_kill_rate();
        assert!(evaluate_completion_gate(&with_mut_ok).passed);
    }

    #[test]
    fn enforces_formal_gate_on_formal_tier() {
        let specs = [locked_spec(ProofTier::Formal)];
        let mut ledger = VerificationLedger::default();
        ledger.record(full_check_rec("h1", true));
        ledger.record(spec_test_rec("s1", "h1", true));
        ledger.record(blast_rec("h1", vec![step4_proof(0)]));
        ledger.record(signoff_rec("qa", RoleId::Qa, None, "h1", true));

        // Formal tier check + legacy FormalCheckRun deserialization
        let missing_formal = evaluate_completion_gate(&base_ctx(
            WorkflowMode::Standard,
            ProofTier::Formal,
            Some("h1"),
            &specs,
            &ledger,
            &[],
        ));
        assert!(
            missing_formal
                .blockers
                .iter()
                .any(|b| b.code == "formal_verification_required")
        );

        let formal_run = FormalCheckRun {
            spec_path: "specs/Lock.tla".to_owned(),
            cfg_path: "specs/Lock.cfg".to_owned(),
            view_path: None,
            sync_commit_sha: Some("abc1234".to_owned()),
            head_sha: Some("h1".to_owned()),
            distinct_states: 10,
            states_generated: 20,
            arrow_count: 2,
            errors: 0,
            falsified: true,
            falsification_detail: None,
            chart_mmd_path: Some("specs/Lock.mmd".to_owned()),
            report_path: None,
            chart_mmd: Some("stateDiagram-v2\n a --> b".to_owned()),
            report_md: None,
            recorded_at_utc: "2026-12-08T00:00:00Z".to_owned(),
            runner: Some("formal-verifier".to_owned()),
        };
        ledger.record(ProofRecord {
            kind: ProofKind::FormalModel,
            commit_sha: Some("h1".to_owned()),
            runner: member("formal-verifier"),
            runner_role: RoleId::FormalVerifier,
            passed: true,
            summary: "ok".to_owned(),
            recorded_at_utc: "2026-12-08T00:00:00Z".to_owned(),
            detail: ProofDetail::FormalModel { run: formal_run },
        });
        let pass_formal = evaluate_completion_gate(&base_ctx(
            WorkflowMode::Standard,
            ProofTier::Formal,
            Some("h1"),
            &specs,
            &ledger,
            &[],
        ));
        assert!(pass_formal.passed, "{pass_formal:?}");
        assert!(is_independent_qa_role(RoleId::FormalVerifier));
    }

    #[test]
    fn legacy_verification_ledger_json_migrates_cleanly() {
        let legacy = r#"{
            "last_check_passed": true,
            "last_check_head_sha": "h1",
            "last_check_mode": "full",
            "last_full_check_head_sha": "h1",
            "last_visual_qa_passed": false,
            "last_visual_qa_screenshots": [],
            "full_check_passes": ["h1"],
            "smoke_checks_passed": true,
            "qa_sign_offs": [{
                "verifier": "seam-1",
                "role": "seam-reviewer",
                "approved": true,
                "summary": "seam ok",
                "recorded_at_utc": "2026-12-08T00:00:00Z",
                "commit_sha": "h1",
                "safety_proofs": [{
                    "surface": "gate",
                    "safety_fact": "holds",
                    "proof_step": 4,
                    "command": "cargo test",
                    "exit_code": 0,
                    "observed": "ok"
                }]
            }]
        }"#;
        let ledger: VerificationLedger =
            serde_json::from_str(legacy).unwrap_or_else(|_| unreachable!());
        assert_eq!(ledger.passed_full_check_commits(), vec!["h1".to_owned()]);
        assert_eq!(ledger.all_safety_proofs().len(), 1);
        assert_eq!(
            ledger.sign_offs().next().map(|r| r.runner_role),
            Some(RoleId::Reviewer)
        );
    }

    #[test]
    fn completion_gate_blockers_include_role_and_draft_remediation_hints() {
        let mut ledger = VerificationLedger::default();
        ledger.record(signoff_rec("qa", RoleId::Qa, None, "h1", true));
        let author = member("spec-author");
        let specs = [PddSpec::new(
            "s-draft".to_owned(),
            ProofTier::Formal,
            author,
            Vec::new(),
            Vec::new(),
        )];
        let blocked = evaluate_completion_gate(&base_ctx(
            WorkflowMode::Standard,
            ProofTier::Formal,
            Some("h1"),
            &specs,
            &ledger,
            &[],
        ));
        let detail_for = |code: &str| {
            blocked
                .blockers
                .iter()
                .find(|b| b.code == code)
                .map_or("", |b| b.detail.as_str())
        };

        let safety = detail_for("safety_proof_required");
        for needle in [
            "@reviewer",
            "role: \"reviewer\"",
            "workspace: \"inherit\"",
            "base..HEAD",
            "impact_scan",
            "record_blast_radius",
            "proof_step:4",
            "exit_code:0",
        ] {
            assert!(safety.contains(needle), "missing {needle:?} in: {safety}");
        }

        let formal = detail_for("formal_verification_required");
        for needle in [
            "@formal-verifier",
            "role: \"formal-verifier\"",
            "workspace: \"inherit\"",
            ".swarm/formal/**",
            "run_formal_check",
            "broken variant",
            ".view.mjs",
            "export default",
        ] {
            assert!(formal.contains(needle), "missing {needle:?} in: {formal}");
        }

        let unlocked = detail_for("pdd_spec_unlocked");
        for needle in [
            "submit_spec",
            "supersedes",
            "pdd{action:\"withdraw_spec\", spec_id:\"...\"}",
        ] {
            assert!(
                unlocked.contains(needle),
                "missing {needle:?} in: {unlocked}"
            );
        }
    }

    fn sample_bench_rec(bench: &str, head: &str, passed: bool, trials: u32) -> ProofRecord {
        use crate::core::benchmark::{
            BenchNumber, BenchmarkMetric, BenchmarkRun, ExplainTheNumber,
        };
        let n = |v: f64| BenchNumber::new(v).unwrap_or_else(|_| unreachable!());
        let run = BenchmarkRun {
            bench_name: bench.to_owned(),
            head_sha: Some(head.to_owned()),
            passed,
            teardown_clean: true,
            git_clean: true,
            leaked_processes: 0,
            trials,
            errors: 0,
            regressed: false,
            evidence_dir: "ev".to_owned(),
            metrics: vec![BenchmarkMetric {
                name: "p50".to_owned(),
                unit: "ms".to_owned(),
                lower_is_better: true,
                trials,
                median: n(12.0),
                min: n(10.0),
                max: n(14.0),
                p95: n(14.0),
                cv_pct: n(10.0),
                errors: 0,
                baseline_median: None,
                delta_pct: None,
                max_regression_pct: None,
                regressed: false,
                samples: Vec::new(),
            }],
            explain: Some(ExplainTheNumber {
                workload: "10k rows".to_owned(),
                dominant_limiter: "single-core parser".to_owned(),
                measurement_hygiene: "release, 5 trials".to_owned(),
            }),
            summary: "bench ok".to_owned(),
            recorded_at_utc: "2026-12-10T00:00:00Z".to_owned(),
            runner: Some("qa".to_owned()),
        };
        ProofRecord {
            kind: ProofKind::Benchmark,
            commit_sha: run.head_sha.clone(),
            runner: member("qa"),
            runner_role: RoleId::Qa,
            passed: run.satisfies_gate(None),
            summary: run.summary.clone(),
            recorded_at_utc: run.recorded_at_utc.clone(),
            detail: ProofDetail::Benchmark { run },
        }
    }

    #[test]
    fn enforces_orthogonal_benchmark_gate_without_blocking_ordinary_runs() {
        let specs = [locked_spec(ProofTier::Standard)];
        let benches = vec!["api".to_owned()];
        let mut ledger = VerificationLedger::default();
        ledger.record(full_check_rec("h1", true));
        ledger.record(spec_test_rec("s1", "h1", true));
        ledger.record(blast_rec("h1", vec![step4_proof(0)]));
        ledger.record(signoff_rec("qa", RoleId::Qa, None, "h1", true));

        // 1. Ordinary run with untouched benchmark on disk does NOT block or show Benchmark.
        let mut ordinary = base_ctx(
            WorkflowMode::Standard,
            ProofTier::Standard,
            Some("h1"),
            &specs,
            &ledger,
            &[],
        );
        ordinary.discovered_benchmarks = &benches;
        let res = evaluate_completion_gate(&ordinary);
        assert!(res.passed, "{res:?}");
        assert!(
            !res.obligations
                .iter()
                .any(|o| o.kind == ProofKind::Benchmark)
        );

        // 2. Optional failing benchmark on ordinary run STILL does not block.
        let mut opt_fail_ledger = ledger.clone();
        opt_fail_ledger.record(sample_bench_rec("api", "h1", false, 5));
        ordinary.ledger = &opt_fail_ledger;
        assert!(evaluate_completion_gate(&ordinary).passed);

        // 3. Optional passing benchmark on ordinary run surfaces as non-required Pass.
        let mut opt_pass_ledger = ledger.clone();
        opt_pass_ledger.record(sample_bench_rec("api", "h1", true, 5));
        ordinary.ledger = &opt_pass_ledger;
        let res_opt_pass = evaluate_completion_gate(&ordinary);
        assert!(res_opt_pass.passed);
        assert!(res_opt_pass.obligations.iter().any(|o| {
            o.kind == ProofKind::Benchmark && !o.required && o.status == ObligationStatus::Pass
        }));

        // 4. Triggered by bench_files_changed -> Pending -> Failed -> Stale -> Pass.
        let mut req_ctx = base_ctx(
            WorkflowMode::Standard,
            ProofTier::Standard,
            Some("h1"),
            &specs,
            &ledger,
            &[],
        );
        req_ctx.bench_files_changed = true;
        req_ctx.discovered_benchmarks = &benches;
        let pending = evaluate_completion_gate(&req_ctx);
        assert!(!pending.passed);
        let blocker = pending
            .blockers
            .iter()
            .find(|b| b.code == "benchmark_required")
            .unwrap_or_else(|| unreachable!());
        assert!(blocker.detail.contains("@qa") && blocker.detail.contains("run_benchmark"));
        assert!(pending.obligations.iter().any(|o| {
            o.kind == ProofKind::Benchmark && o.required && o.status == ObligationStatus::Pending
        }));

        let mut fail_led = ledger.clone();
        fail_led.record(sample_bench_rec("api", "h1", true, 3));
        req_ctx.ledger = &fail_led;
        assert!(
            evaluate_completion_gate(&req_ctx)
                .obligations
                .iter()
                .any(|o| {
                    o.kind == ProofKind::Benchmark && o.status == ObligationStatus::Failed
                })
        );

        let mut pass_led = ledger.clone();
        pass_led.record(sample_bench_rec("api", "h1", true, 5));
        req_ctx.ledger = &pass_led;
        assert!(evaluate_completion_gate(&req_ctx).passed);
        req_ctx.current_head_sha = Some("h2");
        assert!(
            evaluate_completion_gate(&req_ctx)
                .obligations
                .iter()
                .any(|o| { o.kind == ProofKind::Benchmark && o.status == ObligationStatus::Stale })
        );
    }
}
