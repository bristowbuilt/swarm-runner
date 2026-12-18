//! The blind judge's brief: the run goal, acceptance scenarios, every final check result
//! (run, failed, waived or not run) on the current tree, run-level factual disclosures, the
//! complete changed-file manifest (hand-written first, generated named only), and an unclipped
//! batch of hand-written diffs. Never member names, model names, or peer review comments.

use std::fmt::Write as _;

use swarm_core::council::CouncilRound;
use swarm_core::gates::{DecisionKind, ProofKind, gate_for, has_approved_gate_override};
use swarm_core::scheduler::RunSnapshot;
use swarm_core::ticket::TicketState;

use crate::context::{RunCtx, clip};
use crate::review_input::{DiffBatch, ReviewPacket};

/// Bytes of the owner's CLI override reason quoted in a judge brief.
const OVERRIDE_REASON_BYTES: usize = 500;

/// Extra factual disclosures printed in the blind judge brief ONLY when present.
///
/// Integration hook for sibling branches: connect `RunSnapshot` fields produced by Worker A
/// and Worker B inside [`extract_run_facts`] below. Keep every entry strictly blind (never
/// include member names, model names, or provider/family names).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct JudgeBriefFacts {
    /// Pre-existing baseline check failures the owner chose to proceed with (Worker B).
    /// Expected on `RunSnapshot`, e.g. `baseline_failures: Vec<...>` -> concise `"<check>: <summary>"`.
    pub baseline_failures: Vec<String>,
    /// Count of owner model reassignments that overrode a family-independence rule (Worker A).
    /// Expected on `RunSnapshot`, e.g. `family_rule_override_count` / `model_overrides` with override flag.
    pub family_rule_overrides: usize,
    /// `(running_judges, configured_judges)` when a council runs with fewer judges than configured
    /// (Worker A: owner proceeded without a faulted judge).
    pub reduced_council: Option<(usize, usize)>,
}

/// Extracts strictly blind run facts from `snap` / `round`: pre-existing baseline failures,
/// owner family-rule override count, and reduced council counts (never member, model, provider
/// or family names).
pub(crate) fn extract_run_facts(
    snap: &RunSnapshot,
    round: Option<&CouncilRound>,
) -> JudgeBriefFacts {
    let baseline_failures = snap
        .known_baseline_failures()
        .iter()
        .map(|f| f.summary.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let family_rule_overrides = snap
        .model_reassignments
        .iter()
        .filter(|r| r.family_rule_override.is_some())
        .count();
    let reduced_council = round
        .and_then(CouncilRound::reduced_record)
        .map(|rec| (rec.active_judges, rec.configured_judges));
    JudgeBriefFacts {
        baseline_failures,
        family_rule_overrides,
        reduced_council,
    }
}

/// Renders non-empty run facts in plain blind words (never member names or model names).
pub(crate) fn run_fact_lines(facts: &JudgeBriefFacts) -> Vec<String> {
    let mut lines = Vec::new();
    for failure in &facts.baseline_failures {
        let trimmed = failure.trim();
        if !trimmed.is_empty() {
            lines.push(format!(
                "baseline check failure present before run (owner chose to proceed): {}",
                clip(trimmed, OVERRIDE_REASON_BYTES)
            ));
        }
    }
    if facts.family_rule_overrides > 0 {
        lines.push(format!(
            "model family independence rule was overridden by owner for {} reassignment(s) in this run",
            facts.family_rule_overrides
        ));
    }
    if let Some((running, configured)) = facts.reduced_council
        && running < configured
    {
        lines.push(format!(
            "this blind council is running with {running} of {configured} configured judge(s)"
        ));
    }
    lines
}

/// Builds one blind judge brief for `batch` (`batch_index` 1-based out of `batch_total`).
/// When `missing_followup` is `Some`, formats a targeted follow-up turn asking the judge to
/// cover the listed unreviewed files. Never exposes member names, model names, or peer comments.
pub(crate) fn compose_blind_judge_brief(
    ctx: &RunCtx,
    packet: &ReviewPacket,
    batch: &DiffBatch,
    batch_index: usize,
    batch_total: usize,
    missing_followup: Option<&[String]>,
) -> String {
    let snap = ctx.snap();
    let facts = extract_run_facts(&snap, snap.council.as_ref());
    compose_blind_judge_brief_with_facts(
        &ctx.goal,
        &snap,
        &facts,
        packet,
        batch,
        batch_index,
        batch_total,
        missing_followup,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "pure brief formatter testable without RunCtx"
)]
pub(crate) fn compose_blind_judge_brief_with_facts(
    goal: &str,
    snap: &RunSnapshot,
    facts: &JudgeBriefFacts,
    packet: &ReviewPacket,
    batch: &DiffBatch,
    batch_index: usize,
    batch_total: usize,
    missing_followup: Option<&[String]>,
) -> String {
    let mut out = format!("Goal of the change:\n{}\n", goal.trim());

    let tickets_with_scenarios: Vec<_> = snap
        .tickets
        .iter()
        .filter(|t| t.state != TicketState::Cancelled && !t.acceptance_scenarios.is_empty())
        .collect();
    if !tickets_with_scenarios.is_empty() {
        out.push_str("\n## Acceptance scenarios to audit\n");
        for ticket in tickets_with_scenarios {
            let _ = writeln!(out, "### `{}` — {}", ticket.id, ticket.title.trim());
            for scenario in &ticket.acceptance_scenarios {
                let _ = writeln!(out, "- {}", scenario.trim());
            }
        }
    }

    let checks = final_check_lines(snap);
    if !checks.is_empty() {
        out.push_str("\n## Mechanical final checks on this tree\n");
        for line in checks {
            let _ = writeln!(out, "- {line}");
        }
    }

    let fact_lines = run_fact_lines(facts);
    if !fact_lines.is_empty() {
        out.push_str("\n## Run facts\n");
        for line in fact_lines {
            let _ = writeln!(out, "- {line}");
        }
    }

    out.push('\n');
    out.push_str(&packet.format_manifest());

    if let Some(missing) = missing_followup {
        out.push_str("\n## Follow-up: unreviewed hand-written files\n");
        out.push_str(
            "Your previous submission did not cover every hand-written changed file. \
             Review the remaining files below and list every file you reviewed in `reviewed_files`:\n",
        );
        for path in missing {
            let _ = writeln!(out, "- `{path}`");
        }
    }

    out.push_str(
        "\nThe working directory is a `.git`-free export of the finished code (you may read any \
         file in it). ",
    );
    let batch_files = batch
        .files
        .iter()
        .map(|p| format!("`{p}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let is_subset = missing_followup.is_some() || batch.files.len() < packet.hand_written.len();
    match (batch_total > 1, is_subset) {
        (true, true) => {
            let _ = writeln!(
                out,
                "The remaining hand-written files to review are delivered in {batch_total} \
                 unclipped diff batches; this is batch {batch_index} of {batch_total} covering: \
                 {batch_files}."
            );
        }
        (true, false) => {
            let _ = writeln!(
                out,
                "This change is delivered in {batch_total} unclipped diff batches; this is batch \
                 {batch_index} of {batch_total} covering: {batch_files}."
            );
        }
        (false, true) => {
            let _ = writeln!(
                out,
                "The complete unclipped diff for the remaining hand-written file(s) \
                 ({batch_files}) follows below (nothing is clipped)."
            );
        }
        (false, false) => {
            out.push_str(
                "Every hand-written changed file's complete diff against the starting point \
                 follows below (nothing is clipped).\n",
            );
        }
    }

    if batch.chunks.is_empty() {
        out.push_str("\n(No hand-written file diffs in this batch.)\n");
    } else {
        let _ = write!(out, "\n```diff\n{}```\n", batch.render_diff());
    }

    out.push_str(
        "\nIn your reply, include `reviewed_files` listing the exact repo-relative paths of every \
         hand-written file you actually reviewed.\n",
    );
    out
}

/// The latest result of every final check on the current tree, plus every gate the owner
/// waived there: a judge must be told a failed gate was waived, not only what passed.
fn final_check_lines(snap: &RunSnapshot) -> Vec<String> {
    let Some(tree) = snap.code_tree_oid.as_ref() else {
        return Vec::new();
    };
    let waived = |gate: &str| has_approved_gate_override(&snap.decisions, &snap.run_id, tree, gate);
    let on_tree = || snap.proofs.iter().filter(|p| p.code_tree_oid == *tree);
    let (mut kinds, mut covered, mut lines) = (Vec::new(), Vec::<String>::new(), Vec::new());
    for kind in on_tree().map(|p| &p.kind) {
        if gate_for(kind).is_some() && !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    for kind in kinds {
        let (Some(gate), Some(latest)) = (gate_for(kind), on_tree().rfind(|p| p.kind == *kind))
        else {
            continue;
        };
        let verdict = match (latest.passed, latest.inherited_from_baseline, waived(&gate)) {
            (true, _, _) => "passed",
            (false, true, _) => "FAILED (inherited from baseline)",
            (false, false, true) => "FAILED, waived by owner decision",
            (false, false, false) => "FAILED",
        };
        if !latest.passed {
            covered.push(gate);
        }
        let label = match kind {
            ProofKind::ProjectCheck(id) => format!("project_check:{id}"),
            ProofKind::SpecTests => "spec_tests".to_owned(),
            _ => "full_check".to_owned(),
        };
        lines.push(format!("`{label}` {verdict}: {}", latest.summary.trim()));
    }
    // A required check with no result on this tree never ran (its gate was waived before it
    // got the chance): the judge must not read silence as a pass.
    let mut unrun: Vec<(String, String)> = snap
        .all_required_project_checks()
        .into_iter()
        .filter(|id| !on_tree().any(|p| p.kind == ProofKind::ProjectCheck(id.clone())))
        .filter_map(|id| {
            let gate = gate_for(&ProofKind::ProjectCheck(id.clone()))?;
            Some((format!("project_check:{id}"), gate))
        })
        .collect();
    if snap.rigour.requires_spec()
        && !on_tree().any(|p| p.kind == ProofKind::SpecTests)
        && let Some(gate) = gate_for(&ProofKind::SpecTests)
    {
        unrun.push(("spec_tests".to_owned(), gate));
    }
    for (label, gate) in unrun {
        let verdict = if waived(&gate) {
            covered.push(gate);
            "NOT RUN, waived by owner decision"
        } else {
            "NOT RUN"
        };
        lines.push(format!("`{label}` {verdict}"));
    }
    for card in &snap.decisions {
        if let Some(gate) = card.gate_id.as_deref()
            && !covered.iter().any(|c| c == gate)
            && card.kind == DecisionKind::GateOverride
            && waived(gate)
        {
            covered.push(gate.to_owned());
            lines.push(format!("gate `{gate}` waived by owner decision"));
        }
    }
    if let Some(reason) = snap
        .cli_override_reason
        .as_deref()
        .filter(|r| !r.trim().is_empty())
    {
        // The reason is the owner's free text: bound what reaches the blind judge's brief.
        let reason = clip(reason.trim(), OVERRIDE_REASON_BYTES);
        lines.push(format!(
            "owner CLI override in effect (waivable failed gates are waived): {reason}"
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use swarm_core::ids::{CommitSha, RepoId, RunId, TreeOid};
    use swarm_core::scheduler::RunSnapshot;
    use swarm_core::types::{BudgetConfig, ModelFamily, Rigour};

    use super::{
        JudgeBriefFacts, OVERRIDE_REASON_BYTES, compose_blind_judge_brief_with_facts,
        final_check_lines, run_fact_lines,
    };
    use crate::review_input::{ReviewFile, ReviewPacket};

    #[test]
    fn override_reason_is_bounded_in_the_judge_brief() -> Result<(), Box<dyn std::error::Error>> {
        let mut snap = RunSnapshot::new(
            RepoId::parse("repo")?,
            RunId::parse("run-1")?,
            Rigour::Fast,
            CommitSha::parse(&"a".repeat(40))?,
            TreeOid::parse(&"b".repeat(40))?,
            vec![ModelFamily::Claude, ModelFamily::OpenAi],
            Vec::new(),
            BudgetConfig::default(),
        )?;
        snap.cli_override_reason = Some("x".repeat(10 * OVERRIDE_REASON_BYTES));
        let lines = final_check_lines(&snap);
        let line = lines.last().ok_or("no override line")?;
        assert!(
            line.len() < 2 * OVERRIDE_REASON_BYTES,
            "{} bytes",
            line.len()
        );
        assert!(line.ends_with("[truncated]"));
        Ok(())
    }

    #[test]
    fn run_facts_print_only_when_present_and_stay_blind() -> Result<(), Box<dyn std::error::Error>>
    {
        assert_eq!(
            run_fact_lines(&JudgeBriefFacts::default()),
            Vec::<String>::new()
        );
        let facts = JudgeBriefFacts {
            baseline_failures: vec!["cargo test: 2 existing tests failing".to_owned()],
            family_rule_overrides: 1,
            reduced_council: Some((2, 3)),
        };
        let lines = run_fact_lines(&facts);
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("baseline check failure"));
        assert!(lines[1].contains("overridden by owner for 1 reassignment"));
        assert!(lines[2].contains("2 of 3 configured judge"));
        let snap = RunSnapshot::new(
            RepoId::parse("repo")?,
            RunId::parse("run-2")?,
            Rigour::Fast,
            CommitSha::parse(&"a".repeat(40))?,
            TreeOid::parse(&"b".repeat(40))?,
            vec![ModelFamily::Claude, ModelFamily::OpenAi],
            Vec::new(),
            BudgetConfig::default(),
        )?;
        let packet = ReviewPacket {
            hand_written: vec![ReviewFile {
                path: "src/lib.rs".to_owned(),
                added_lines: Some(1),
                deleted_lines: Some(0),
                is_binary: false,
                diff: "diff --git a/src/lib.rs b/src/lib.rs\n+pub fn x() {}\n".to_owned(),
            }],
            generated: Vec::new(),
        };
        let batches = packet.batches(1024);
        let brief = compose_blind_judge_brief_with_facts(
            "Ship feature",
            &snap,
            &facts,
            &packet,
            &batches[0],
            1,
            1,
            None,
        );
        assert!(brief.contains("## Run facts"));
        for forbidden in [
            "claude",
            "codex",
            "gemini",
            "anthropic",
            "openai",
            "judge-1-1",
        ] {
            assert!(
                !brief.to_ascii_lowercase().contains(forbidden),
                "brief leaked {forbidden}"
            );
        }
        Ok(())
    }

    #[test]
    fn full_later_round_ignores_prior_reduced_councils_and_followup_brief_names_subset()
    -> Result<(), Box<dyn std::error::Error>> {
        use swarm_core::controls::ReducedCouncilRecord;
        use swarm_core::council::CouncilRound;
        use swarm_core::ids::MemberName;

        let mut snap = RunSnapshot::new(
            RepoId::parse("repo")?,
            RunId::parse("run-3")?,
            Rigour::Standard,
            CommitSha::parse(&"a".repeat(40))?,
            TreeOid::parse(&"b".repeat(40))?,
            vec![ModelFamily::Claude, ModelFamily::OpenAi],
            Vec::new(),
            BudgetConfig::default(),
        )?;
        snap.reduced_councils.push(ReducedCouncilRecord {
            round_id: "council-1".to_owned(),
            configured_judges: 2,
            active_judges: 1,
            dropped_judges: Vec::new(),
            degraded_single_family: true,
        });
        let full_round = CouncilRound::new(
            "council-2".to_owned(),
            CommitSha::parse(&"c".repeat(40))?,
            TreeOid::parse(&"d".repeat(40))?,
            1,
            3,
            vec![
                (MemberName::parse("judge-2-1")?, ModelFamily::Claude),
                (MemberName::parse("judge-2-2")?, ModelFamily::OpenAi),
            ],
            false,
        )?;
        let facts = super::extract_run_facts(&snap, Some(&full_round));
        assert_eq!(facts.reduced_council, None);

        let packet = ReviewPacket {
            hand_written: ["src/one.rs", "src/two.rs"]
                .into_iter()
                .map(|p| ReviewFile {
                    path: p.to_owned(),
                    added_lines: Some(1),
                    deleted_lines: Some(0),
                    is_binary: false,
                    diff: format!("diff --git a/{p} b/{p}\n+pub fn x() {{}}\n"),
                })
                .collect(),
            generated: Vec::new(),
        };
        let missing = vec!["src/two.rs".to_owned()];
        let batches = packet.batches_for_paths(&missing, 1024);
        assert_eq!(batches.len(), 1);
        let brief = compose_blind_judge_brief_with_facts(
            "Ship feature",
            &snap,
            &facts,
            &packet,
            &batches[0],
            1,
            1,
            Some(&missing),
        );
        assert!(!brief.contains("Every hand-written changed file's complete diff"));
        assert!(brief.contains("remaining hand-written file(s) (`src/two.rs`)"));
        Ok(())
    }
}
