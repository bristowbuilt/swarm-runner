//! Detect stalled fixes only when both rounds have comparable, complete evidence.
use std::collections::BTreeSet;

use crate::council::{AuditVerdict, CouncilRound, FindingSeverity, MAX_PRIOR_COUNCIL_FINDINGS};
use crate::paths::normalize_repo_path;
use crate::scheduler_types::RunSnapshot;

#[derive(Default)]
struct Blocking {
    paths: BTreeSet<String>,
    total: usize,
    p0: usize,
}

impl Blocking {
    fn collect<'a>(items: impl Iterator<Item = (FindingSeverity, &'a str)>) -> Option<Self> {
        let mut counts = Self::default();
        for (severity, path) in items {
            if severity.is_blocking() {
                counts.paths.insert(normalize_repo_path(path)?);
                counts.total += 1;
                counts.p0 += usize::from(severity == FindingSeverity::P0);
            }
        }
        Some(counts)
    }
}

pub(crate) fn escalation_detail(snapshot: &RunSnapshot, round: &CouncilRound) -> Option<String> {
    let prior = &snapshot.prev_council_findings;
    if snapshot.completed_council_fix_rounds < 2
        || snapshot.prev_council_head.as_ref()? == &round.head_sha
        || prior.len() >= MAX_PRIOR_COUNCIL_FINDINGS
    {
        return None;
    }
    let before = Blocking::collect(prior.iter().map(|f| (f.severity, f.file_path.as_str())))?;
    let after = Blocking::collect(
        round
            .findings
            .iter()
            .filter(|f| f.audit_verdict == Some(AuditVerdict::Confirmed))
            .map(|f| (f.severity, f.file_path.as_str())),
    )?;
    if after.paths.is_empty()
        || after.paths != before.paths
        || after.total < before.total
        || after.p0 < before.p0
    {
        return None;
    }
    Some(format!(
        "Possible fix-loop oscillation on {}. Confirmed P0/P1 findings by round\n\
         Prior {} total ({} P0)\nCurrent {} total ({} P0)",
        after.paths.into_iter().collect::<Vec<_>>().join(", "),
        before.total,
        before.p0,
        after.total,
        after.p0
    ))
}
