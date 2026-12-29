//! The blind judge's brief: the run goal, acceptance scenarios, every final check result
//! (run, failed, waived or not run) on the current tree, run-level factual disclosures, the
//! complete changed-file manifest (hand-written first, generated named only), and an unclipped
//! batch of hand-written diffs. Never member names, model names, or peer review comments.

use std::fmt::Write as _;

use swarm_core::council::{CouncilRound, CouncilScopeDisposition, PriorCouncilFinding};
use swarm_core::gates::{DecisionKind, ProofKind, gate_for, has_approved_gate_override};
use swarm_core::scheduler::RunSnapshot;
use swarm_core::ticket::TicketState;

use crate::context::{RunCtx, clip};
use crate::review_input::{DiffBatch, ReviewPacket};

/// Bytes of the owner's CLI override reason quoted in a judge brief.
const OVERRIDE_REASON_BYTES: usize = 500;

/// Extra factual disclosures printed in the blind judge brief ONLY when present
/// (strictly blind: never member, model, or provider/family names).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct JudgeBriefFacts {
    pub frozen_paths: Vec<String>,
    pub baseline_failures: Vec<String>,
    pub family_rule_overrides: usize,
    pub reduced_council: Option<(usize, usize)>,
    pub wiring_audit: Option<String>,
    pub scoped_reverification: bool,
    pub prior_confirmed_findings: Vec<PriorCouncilFinding>,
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
        ..JudgeBriefFacts::default()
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
#[expect(
    clippy::too_many_arguments,
    reason = "single-batch blind judge brief builder"
)]
pub(crate) fn compose_blind_judge_brief(
    ctx: &RunCtx,
    packet: &ReviewPacket,
    batch: &DiffBatch,
    batch_index: usize,
    batch_total: usize,
    missing_followup: Option<&[String]>,
    wiring_audit: Option<&str>,
    disposition: CouncilScopeDisposition,
) -> String {
    let snap = ctx.snap();
    let mut facts = extract_run_facts(&snap, snap.council.as_ref());
    facts
        .frozen_paths
        .clone_from(&ctx.config.planning.frozen_paths);
    facts.wiring_audit = wiring_audit.map(ToOwned::to_owned);
    if disposition == CouncilScopeDisposition::Scoped {
        facts.scoped_reverification = true;
        facts
            .prior_confirmed_findings
            .clone_from(&snap.prev_council_findings);
    }
    add_open_defects(&mut facts.prior_confirmed_findings, &snap);
    let brief = compose_blind_judge_brief_with_facts(
        &ctx.goal,
        &snap,
        &facts,
        packet,
        batch,
        batch_index,
        batch_total,
        missing_followup,
    );
    format!("Council scope: {}\n{brief}", serde_json::json!(disposition))
}

/// Adds every open defect confirmed on other code than the round reviews: a clean review clears
/// it, so its judges must have looked for it. One confirmed on this very code is not mentioned
/// (the judges stay blind to it), and their review does not clear it.
fn add_open_defects(prior: &mut Vec<PriorCouncilFinding>, snap: &RunSnapshot) {
    let Some(round) = &snap.council else {
        return;
    };
    for d in &snap.unresolved_defects {
        if d.code_tree_oid.as_ref() == Some(&round.code_tree_oid)
            || prior
                .iter()
                .any(|p| p.file_path == d.file_path && p.summary == d.summary)
        {
            continue;
        }
        prior.push(PriorCouncilFinding {
            severity: d.severity,
            file_path: d.file_path.clone(),
            summary: d.summary.clone(),
            audit_note: None,
        });
    }
}

/// Renders all non-cancelled tickets' acceptance scenarios as a flat, anonymized markdown
/// section (never including `ticket.id` or `ticket.title`) for blind judge and audit briefs.
pub(crate) fn render_anonymized_acceptance_scenarios(snap: &RunSnapshot) -> Option<String> {
    let scenarios: Vec<&str> = snap
        .tickets
        .iter()
        .filter(|t| t.state != TicketState::Cancelled)
        .flat_map(|t| t.acceptance_scenarios.iter())
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if scenarios.is_empty() {
        return None;
    }
    let mut out = String::from("## Acceptance scenarios to audit\n");
    for scenario in scenarios {
        let _ = writeln!(out, "- {scenario}");
    }
    Some(out)
}

fn append_constraints<'a>(out: &mut String, heading: &str, items: impl Iterator<Item = &'a str>) {
    let mut items = items.map(str::trim).filter(|s| !s.is_empty()).peekable();
    if items.peek().is_some() {
        let _ = writeln!(out, "\n## {heading}");
        for item in items {
            let _ = writeln!(out, "- {item}");
        }
    }
}

// Only the rule text belongs in a blind review. IDs and sources can identify participants.
fn render_blind_constraints(out: &mut String, snap: &RunSnapshot, facts: &JudgeBriefFacts) {
    if let Some(spec) = &snap.spec_brief {
        append_constraints(
            out,
            "Run invariants",
            spec.invariants.iter().map(|i| i.rule.as_str()),
        );
        append_constraints(
            out,
            "Non-goals (out of scope)",
            spec.non_goals.iter().map(String::as_str),
        );
    }
    append_constraints(
        out,
        "Frozen paths (must remain unchanged)",
        facts.frozen_paths.iter().map(String::as_str),
    );
}

fn render_reverification_scope(out: &mut String, facts: &JudgeBriefFacts) {
    if facts.scoped_reverification {
        out.push_str("\n## Re-verification scope (post-fix diff only)\n");
        out.push_str(
            "This is a targeted re-verification pass after a follow-up fix. The diff below covers \
             ONLY the changes introduced since the previous review snapshot (the complete \
             `.git`-free codebase export is still readable on disk for checking surrounding code \
             and cross-file callers).\n\
             Check only the listed defects and regressions introduced by the fix.\n",
        );
    }
    if facts.prior_confirmed_findings.is_empty() {
        return;
    }
    out.push_str(if facts.scoped_reverification {
        "\n### Confirmed blocking defects being verified\n"
    } else {
        "\n## Earlier confirmed blocking defects\n\
         Check each one in this code and report it again if it is still there.\n"
    });
    for item in &facts.prior_confirmed_findings {
        let _ = write!(
            out,
            "- [{:?}] `{}`: {}",
            item.severity, item.file_path, item.summary
        );
        if let Some(note) = item
            .audit_note
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let _ = write!(out, " (audit note: {note})");
        }
        out.push('\n');
    }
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

    if let Some(scenarios) = render_anonymized_acceptance_scenarios(snap) {
        let _ = write!(out, "\n{scenarios}");
    }

    render_blind_constraints(&mut out, snap, facts);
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

    if let Some(a) = facts
        .wiring_audit
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let _ = write!(out, "\n{a}\n");
    }

    render_reverification_scope(&mut out, facts);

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
         file in it). Shell execution (`run_command`, `bash`, or any shell command) is forbidden \
         and immediately aborts the turn; inspect files and cross-file callers and imports using \
         only `read_file`/`Read` and read-only search tools (`search_export`, \
         `list_export_files`, `Glob`/`Grep`) to verify contracts stay aligned. ",
    );
    let is_subset = missing_followup.is_some() || batch.files.len() < packet.hand_written.len();
    render_batch_scope(
        &mut out,
        batch,
        batch_index,
        batch_total,
        is_subset,
        facts.scoped_reverification,
    );

    if batch.chunks.is_empty() {
        out.push_str("\n(No hand-written file diffs in this batch.)\n");
    } else {
        let _ = write!(out, "\n```diff\n{}```\n", batch.render_diff());
    }

    out.push_str(
        "\nIn your reply, include `reviewed_files` listing the exact repo-relative paths of every \
         hand-written file you actually reviewed.\n",
    );
    out.push_str(&crate::review_batches::multi_batch_reply_reminder(
        batch,
        batch_index,
        batch_total,
    ));
    out
}

fn render_batch_scope(
    out: &mut String,
    batch: &DiffBatch,
    batch_index: usize,
    batch_total: usize,
    is_subset: bool,
    targeted: bool,
) {
    let batch_files = batch
        .files
        .iter()
        .map(|p| format!("`{p}`"))
        .collect::<Vec<_>>()
        .join(", ");
    if targeted || is_subset || crate::review_batches::is_multi_batch_turn(batch, batch_total) {
        out.push_str(
            "The targeted or batch scope overrides blanket checks of all scenarios and files. \
             Limit findings and `reviewed_files` to this assignment. A defect in an unchanged file \
             caused by an assigned change counts. Report it against the assigned file in `file_path`.\n",
        );
    }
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
                "Every hand-written changed file's complete diff for this review range \
                 follows below (nothing is clipped).\n",
            );
        }
    }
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
            (false, false, true) => "FAILED, waived by recorded decision",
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
    if snap.requires_regression_suite()
        && !on_tree().any(|p| p.kind == ProofKind::SpecTests)
        && let Some(gate) = gate_for(&ProofKind::SpecTests)
    {
        unrun.push(("spec_tests".to_owned(), gate));
    }
    for (label, gate) in unrun {
        let verdict = if waived(&gate) {
            covered.push(gate);
            "NOT RUN, waived by recorded decision"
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
            lines.push(format!("gate `{gate}` waived by recorded decision"));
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
#[path = "council_brief_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "council_brief_scope_tests.rs"]
mod scope_tests;
