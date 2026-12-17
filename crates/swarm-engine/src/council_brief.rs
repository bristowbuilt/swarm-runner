//! The blind judge's brief: the run goal, acceptance scenarios, every final check result
//! (run, failed, waived or not run) on the current tree, and the diff. Never member names or
//! peer review comments.

use std::fmt::Write as _;

use swarm_core::gates::{DecisionKind, ProofKind, gate_for, has_approved_gate_override};
use swarm_core::scheduler::RunSnapshot;
use swarm_core::ticket::TicketState;

use crate::context::{RunCtx, clip};
use crate::flow_build::MAX_DIFF_BYTES;

/// Builds the blind judge brief with the run goal, every non-cancelled ticket's acceptance
/// scenarios, every final check result and owner-waived gate on the current tree, and
/// the unified diff (never exposing member names or peer review comments).
pub(crate) fn compose_blind_judge_brief(ctx: &RunCtx, diff: &str) -> String {
    let snap = ctx.snap();
    let mut out = format!("Goal of the change:\n{}\n", ctx.goal.trim());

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

    let checks = final_check_lines(&snap);
    if !checks.is_empty() {
        out.push_str("\n## Mechanical final checks on this tree\n");
        for line in checks {
            let _ = writeln!(out, "- {line}");
        }
    }

    let facts = council_fact_lines(&snap);
    if !facts.is_empty() {
        out.push_str("\n## Council facts\n");
        for line in facts {
            let _ = writeln!(out, "- {line}");
        }
    }

    let _ = write!(
        out,
        "\nThe working directory is the finished code. Its diff against the starting point:\n```diff\n{}\n```\n",
        clip(diff, MAX_DIFF_BYTES)
    );
    out
}

/// Bytes of the owner's CLI override reason quoted in a judge brief.
const OVERRIDE_REASON_BYTES: usize = 500;

/// The latest result of every final check on the current tree, plus every gate the owner
/// waived there: a judge must be told a failed gate was waived, not only what passed.
fn final_check_lines(snap: &RunSnapshot) -> Vec<String> {
    let Some(tree) = snap.code_tree_oid.as_ref() else {
        return Vec::new();
    };
    let waived = |gate: &str| has_approved_gate_override(&snap.decisions, &snap.run_id, tree, gate);
    let on_tree = || snap.proofs.iter().filter(|p| p.code_tree_oid == *tree);
    let (mut kinds, mut covered, mut lines) = (Vec::new(), Vec::new(), Vec::new());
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
        let verdict = match (latest.passed, waived(gate)) {
            (true, _) => "passed",
            (false, true) => "FAILED, waived by owner decision",
            (false, false) => "FAILED",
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
    let mut unrun: Vec<(String, &str)> = snap
        .all_required_project_checks()
        .into_iter()
        .filter(|id| !on_tree().any(|p| p.kind == ProofKind::ProjectCheck(id.clone())))
        .map(|id| (format!("project_check:{id}"), "required_project_checks"))
        .collect();
    if snap.rigour.requires_spec() && !on_tree().any(|p| p.kind == ProofKind::SpecTests) {
        unrun.push(("spec_tests".to_owned(), "locked_spec_tests"));
    }
    for (label, gate) in unrun {
        let verdict = if waived(gate) {
            covered.push(gate);
            "NOT RUN, waived by owner decision"
        } else {
            "NOT RUN"
        };
        lines.push(format!("`{label}` {verdict}"));
    }
    for card in &snap.decisions {
        if let Some(gate) = card.gate_id.as_deref()
            && !covered.contains(&gate)
            && card.kind == DecisionKind::GateOverride
            && waived(gate)
        {
            covered.push(gate);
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

/// Facts about the council itself (owner cross-family overrides and reduced councils).
fn council_fact_lines(snap: &RunSnapshot) -> Vec<String> {
    let mut lines = Vec::new();
    for r in &snap.model_reassignments {
        if let Some(rule) = r.family_rule_override.as_deref() {
            let mut line = format!(
                "owner overrode cross-family separation ({}) -> {}/{} (family {:?})",
                clip(rule, OVERRIDE_REASON_BYTES),
                r.provider,
                r.model,
                r.family
            );
            if let Some(reason) = r.reason.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let _ = write!(line, ": {}", clip(reason, OVERRIDE_REASON_BYTES));
            }
            lines.push(line);
        }
    }
    let mut reduced = snap.reduced_councils.clone();
    if let Some(round) = &snap.council
        && let Some(rec) = round.reduced_record()
        && !reduced.iter().any(|r| r.round_id == rec.round_id)
    {
        reduced.push(rec);
    }
    for rec in reduced {
        let mut line = format!(
            "reduced council in {}: running with {} of {} configured judges ({} judge(s) dropped by owner decision)",
            rec.round_id,
            rec.active_judges,
            rec.configured_judges,
            rec.dropped_judges.len()
        );
        if rec.degraded_single_family {
            line.push_str(" [single-family]");
        }
        lines.push(line);
    }
    lines
}

#[cfg(test)]
mod tests {
    use swarm_core::ids::{CommitSha, RepoId, RunId, TreeOid};
    use swarm_core::scheduler::RunSnapshot;
    use swarm_core::types::{BudgetConfig, Rigour};

    use super::{OVERRIDE_REASON_BYTES, final_check_lines};

    #[test]
    fn override_reason_is_bounded_in_the_judge_brief() -> Result<(), Box<dyn std::error::Error>> {
        let mut snap = RunSnapshot::new(
            RepoId::parse("repo")?,
            RunId::parse("run-1")?,
            Rigour::Fast,
            CommitSha::parse(&"a".repeat(40))?,
            TreeOid::parse(&"b".repeat(40))?,
            Vec::new(),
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
}
