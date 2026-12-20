//! Stage-2 `TraceAudit` prompt assembly and cross-family avoidance helpers.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use swarm_core::council::{AuditVerdict, CouncilFinding, CouncilRound};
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
    round
        .findings
        .iter()
        .filter(|f| f.severity.is_blocking() && f.audit_verdict == Some(AuditVerdict::Confirmed))
        .map(|f| f.id)
        .collect()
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
                let _ = writeln!(out, "- [{}] {}", inv.id.trim(), inv.rule.trim());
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

#[expect(
    clippy::too_many_arguments,
    reason = "pure audit brief formatter testable without RunCtx"
)]
pub(crate) fn format_trace_audit_brief(
    goal: &str,
    snap: &RunSnapshot,
    base_sha: &str,
    head_sha: &str,
    manifest: &str,
    batch_note: &str,
    batch_diff: &str,
    findings_text: &str,
) -> String {
    let context = render_trace_audit_context(snap);
    format!(
        "Run goal:\n{}\n{context}\nBase..HEAD range: {base_sha}..{head_sha}\n\n{manifest}\n\
         Unified diff ({base_sha}..{head_sha}){batch_note}:\n```diff\n{batch_diff}```\n\n\
         Blind council findings to trace on the run-root head {head_sha}:\n{findings_text}\n\
         If multiple findings describe the same root defect, confirm the canonical finding and \
         set `duplicate_of` to its `finding_id` on the duplicates.",
        goal.trim()
    )
}
