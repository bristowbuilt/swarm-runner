//! Stage-2 `TraceAudit` prompt assembly and cross-family avoidance helpers.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use swarm_core::council::{CouncilFinding, CouncilRound, CouncilScopeDisposition, FindingSeverity};
use swarm_core::scheduler::RunSnapshot;
use swarm_core::types::{ModelFamily, RoleId};

use crate::council_brief::render_anonymized_acceptance_scenarios;

/// Collects finding-judge families and distinct builder families so `TraceAudit` avoids them
/// whenever another healthy family is available (preserving 1- and 2-family fallback).
pub(crate) fn trace_audit_avoid_families(
    snap: &RunSnapshot,
    round: &CouncilRound,
    finding_ids: &[u64],
) -> Vec<ModelFamily> {
    let mut families = BTreeSet::new();
    for f in round
        .findings
        .iter()
        .filter(|f| finding_ids.contains(&f.id))
    {
        families.insert(f.judge_family.clone());
    }
    for builder in snap.ticket_builders.values() {
        if let Some(r) = snap.active_model_reassignment(builder, RoleId::Builder, None) {
            families.insert(r.family.clone());
        }
    }
    families.into_iter().collect()
}

/// Returns already-confirmed blocking finding IDs in `round` that may serve as canonical
/// `duplicate_of` targets.
pub(crate) fn blocking_confirmed_ids(round: &CouncilRound) -> BTreeSet<u64> {
    round.confirmed_blocking().map(|f| f.id).collect()
}

/// Every P0 finding of `round`, whatever its verdict.
pub(crate) fn p0_finding_ids(round: &CouncilRound) -> BTreeSet<u64> {
    let p0 = |f: &&CouncilFinding| f.severity == FindingSeverity::P0;
    round.findings.iter().filter(p0).map(|f| f.id).collect()
}

/// Returns only findings from `findings` that have not yet received an audit verdict in `verdicts`.
pub(crate) fn pending_audit_findings<'a>(
    findings: &[&'a CouncilFinding],
    already_verdicted: &BTreeSet<u64>,
) -> Vec<&'a CouncilFinding> {
    findings
        .iter()
        .copied()
        .filter(|f| !already_verdicted.contains(&f.id))
        .collect()
}

/// Renders invariants, out-of-scope non-goals, anonymized acceptance scenarios, and known
/// baseline failures so `TraceAudit` can separate real defects from baseline/out-of-scope items.
pub(crate) fn render_trace_audit_context(snap: &RunSnapshot) -> String {
    let mut out = String::new();
    if let Some(scenarios) = render_anonymized_acceptance_scenarios(snap) {
        let _ = write!(out, "\n{scenarios}");
    }
    if let Some(brief) = snap.spec_brief.as_ref() {
        let invariants: Vec<_> = brief
            .invariants
            .iter()
            .filter(|i| !i.rule.trim().is_empty())
            .collect();
        if !invariants.is_empty() {
            out.push_str("\n## Run invariants\n");
            for inv in invariants {
                let _ = write!(out, "- [{}] {}", inv.id.trim(), inv.rule.trim());
                let source = inv.source.trim();
                if !source.is_empty() {
                    let _ = write!(out, " (source: {source})");
                }
                out.push('\n');
            }
        }
        let non_goals: Vec<_> = brief
            .non_goals
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if !non_goals.is_empty() {
            out.push_str("\n## Non-goals (out of scope)\n");
            for item in non_goals {
                let _ = writeln!(out, "- {item}");
            }
        }
    }
    let baseline = snap.known_baseline_failures();
    if !baseline.is_empty() {
        out.push_str("\n## Known baseline failures on the untouched base commit\n");
        for item in baseline {
            let _ = writeln!(out, "- {}", item.summary.trim());
        }
    }
    out
}

/// Returns `" (batch <index> of <total>)"` when `total > 1`, else an empty string.
pub(crate) fn trace_audit_batch_note(index: usize, total: usize) -> String {
    if total > 1 {
        format!(" (batch {index} of {total})")
    } else {
        String::new()
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "pure audit brief formatter testable without RunCtx"
)]
pub(crate) fn format_trace_audit_brief(
    goal: &str,
    snap: &RunSnapshot,
    base_sha: &str,
    diff_from: &str,
    disposition: CouncilScopeDisposition,
    head_sha: &str,
    manifest: &str,
    batch_note: &str,
    batch_diff: &str,
    findings_text: &str,
) -> String {
    let context = render_trace_audit_context(snap);
    let label = serde_json::json!(disposition);
    let scope = if disposition == CouncilScopeDisposition::Scoped {
        "Scoped post-fix re-verification diff from the previous council head. \
         Defects introduced earlier in this run are not pre-existing baseline issues."
    } else {
        "Full run diff from the original base (no post-fix scope)."
    };
    let batch_reminder = if batch_note.trim().is_empty() {
        String::new()
    } else {
        format!(
            "\n\nIMPORTANT{batch_note}: You MUST return the exact JSON reply contract \
             (`submit_audit_verdicts` or the JSON object with `verdicts`) for this batch — \
             never reply with a plain-text acknowledgment or wait for the next batch. \
             Include verdicts for every finding you can resolve from this batch and the \
             workspace. Resolve all remaining findings by the final batch."
        )
    };
    format!(
        "Run goal:\n{}\n{context}\nOriginal run base SHA: {base_sha}\n\
         Council scope: {label}\nBase..HEAD range: {diff_from}..{head_sha}\n{scope}\n\n{manifest}\n\
         Unified diff ({diff_from}..{head_sha}){batch_note}:\n```diff\n{batch_diff}```\n\n\
         Blind council findings to trace on the run-root head {head_sha}:\n{findings_text}\n\
         If multiple findings describe the same root defect, confirm the canonical finding and \
         use verdict `duplicate` with mandatory `duplicate_of` set to its integer `finding_id` \
         in this round. A note alone is insufficient. Return a verdict for each pending finding.{batch_reminder}",
        goal.trim()
    )
}

#[cfg(test)]
mod tests {
    use swarm_core::ids::{CommitSha, RepoId, RunId, TreeOid};
    use swarm_core::scheduler::RunSnapshot;
    use swarm_core::types::{BudgetConfig, ModelFamily, Rigour};

    use super::{format_trace_audit_brief, trace_audit_batch_note};

    #[test]
    fn multi_batch_trace_audit_brief_emits_json_reply_contract_reminder()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut snap = RunSnapshot::new(
            RepoId::parse("repo-1")?,
            RunId::parse("run-audit-batch")?,
            Rigour::Standard,
            CommitSha::parse(&"a".repeat(40))?,
            TreeOid::parse(&"b".repeat(40))?,
            vec![ModelFamily::Claude],
            vec![],
            BudgetConfig::default(),
        )?;
        let single_note = trace_audit_batch_note(1, 1);
        assert_eq!(single_note, "");
        let single = format_trace_audit_brief(
            "Ship it",
            &snap,
            "base",
            "base",
            super::CouncilScopeDisposition::InitialFull,
            "head",
            "manifest",
            &single_note,
            "diff",
            "findings",
        );
        assert!(!single.contains("plain-text acknowledgment"));

        assert!(single.contains("Original run base SHA: base"));
        assert!(single.contains("Full run diff from the original base"));
        assert!(!single.contains("## Run invariants"));
        assert!(!single.contains("## Non-goals"));

        snap.spec_brief = Some(swarm_core::spec_brief::RunSpecBrief {
            invariants: vec![swarm_core::spec_brief::SpecInvariant {
                id: "INV-2".into(),
                rule: "Validate receipts".into(),
                source: " docs/rules.md ".into(),
            }],
            ..Default::default()
        });
        let multi_note = trace_audit_batch_note(1, 3);
        assert_eq!(multi_note, " (batch 1 of 3)");
        let multi = format_trace_audit_brief(
            "Ship it",
            &snap,
            "original",
            "previous",
            super::CouncilScopeDisposition::Scoped,
            "head",
            "manifest",
            &multi_note,
            "diff",
            "findings",
        );
        assert!(multi.contains("[INV-2] Validate receipts (source: docs/rules.md)"));
        assert!(multi.contains("Original run base SHA: original"));
        assert!(multi.contains("Base..HEAD range: previous..head"));
        assert!(multi.contains("Unified diff (previous..head)"));
        assert!(multi.contains("Scoped post-fix re-verification"));
        assert!(multi.contains("earlier in this run are not pre-existing baseline issues"));
        assert!(!multi.contains("Full run diff"));
        assert!(multi.contains("IMPORTANT (batch 1 of 3)"));
        assert!(multi.contains("exact JSON reply contract"));
        assert!(multi.contains("plain-text acknowledgment"));
        Ok(())
    }
}
