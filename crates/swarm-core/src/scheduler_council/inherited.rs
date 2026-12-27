//! Recheck a predecessor's report outside the replacement diff without
//! pretending the current judges reviewed an unchanged file.
use super::{
    AuditVerdict, CoreError, CouncilFinding, CouncilOutcome, CouncilRound, CouncilScopeDisposition,
    MemberName, ModelFamily, RunSnapshot, UnresolvedDefectRef, is_same_defect,
};

fn full_manifest(round: &CouncilRound) -> Option<&super::ReviewCoverage> {
    if round.scope_disposition != Some(CouncilScopeDisposition::InitialFull)
        || round.is_reduced()
        || round.degraded_single_family
        || round.expected_judges.len() < 2
    {
        return None;
    }
    let (first, family) = round.expected_judges.first()?;
    let manifest = round.judge_coverage.get(first)?;
    if manifest.files_to_review.is_empty()
        || !round
            .expected_judges
            .iter()
            .any(|(_, other)| other != family)
        || !round.expected_judges.iter().all(|(id, _)| {
            round.submitted_judges.contains(id)
                && round.judge_coverage.get(id).is_some_and(|c| {
                    c.files_to_review == manifest.files_to_review
                        && c.reviewed_files == manifest.files_to_review
                        && c.generated_files == manifest.generated_files
                })
        })
    {
        return None;
    }
    Some(manifest)
}

fn outside(round: &CouncilRound, file: &str) -> bool {
    full_manifest(round).is_some_and(|m| {
        !m.files_to_review
            .iter()
            .chain(&m.generated_files)
            .any(|path| path == file)
    })
}

pub(super) fn queue(
    snapshot: &mut RunSnapshot,
    outcome: CouncilOutcome,
) -> Result<CouncilOutcome, CoreError> {
    if matches!(outcome, CouncilOutcome::WaitingForJudges) {
        return Ok(outcome);
    }
    let Some(round) = snapshot.council.as_mut() else {
        return Err(CoreError::CorruptState("missing CouncilRound".to_owned()));
    };
    for defect in &snapshot.unresolved_defects {
        if defect.origin_run_id == snapshot.run_id
            || !outside(round, &defect.file_path)
            || round
                .findings
                .iter()
                .any(|f| f.is_inherited_check() && is_same_defect(defect, f))
        {
            continue;
        }
        // Keep the predecessor's identity separate from any current reports. Never
        // assign its observations to one of this round's judges.
        let id = round.findings.iter().map(|f| f.id).max().unwrap_or(0) + 1;
        round.findings.push(CouncilFinding {
            id,
            judge_member: MemberName::parse("inherited-report")?,
            judge_family: ModelFamily::Other("historical".into()),
            severity: defect.severity,
            file_path: defect.file_path.clone(),
            summary: defect.summary.clone(),
            auditor: None,
            audit_verdict: None,
            audit_note: None,
        });
    }
    let outcome = round.evaluate();
    round.sync_status(&outcome);
    Ok(outcome)
}

pub(super) fn retired(round: &CouncilRound, defect: &UnresolvedDefectRef) -> bool {
    outside(round, &defect.file_path)
        && round.findings.iter().any(|f| {
            f.is_inherited_check()
                && is_same_defect(defect, f)
                && f.audit_verdict == Some(AuditVerdict::FalsePositive)
                && f.auditor.is_some()
                && f.audit_note
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
        })
}
