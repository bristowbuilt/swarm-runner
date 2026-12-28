//! File-level review coverage tracking for reviewer turns and blind council judges.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::council::{CouncilRound, FindingSeverity};
use crate::paths::normalize_repo_path;

/// Maximum confirmed blocking findings carried into a scoped `council-2+` re-verification brief.
pub const MAX_PRIOR_COUNCIL_FINDINGS: usize = 20;
/// Maximum characters kept per finding summary or audit note in `PriorCouncilFinding`.
pub(crate) const MAX_PRIOR_FINDING_TEXT_CHARS: usize = 400;

/// Strictly blind summary of one confirmed blocking finding from the immediately preceding
/// council round, carried into `council-2+` for targeted fix verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriorCouncilFinding {
    pub severity: FindingSeverity,
    pub file_path: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_note: Option<String>,
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    text.trim().chars().take(max_chars).collect()
}

/// Extracts up to `MAX_PRIOR_COUNCIL_FINDINGS` strictly blind summaries of confirmed
/// blocking (`P0` / `P1`, `AuditVerdict::Confirmed`) findings from `round`.
pub fn confirmed_blocking_blind_summary(round: &CouncilRound) -> Vec<PriorCouncilFinding> {
    round
        .confirmed_blocking()
        .take(MAX_PRIOR_COUNCIL_FINDINGS)
        .map(|f| PriorCouncilFinding {
            severity: f.severity,
            file_path: f.file_path.trim().to_owned(),
            summary: clip_chars(&f.summary, MAX_PRIOR_FINDING_TEXT_CHARS),
            audit_note: f
                .audit_note
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| clip_chars(s, MAX_PRIOR_FINDING_TEXT_CHARS)),
        })
        .collect()
}

/// File-level review coverage for one reviewer turn or one blind judge across its turns.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewCoverage {
    #[serde(
        default,
        skip_serializing_if = "crate::delivery::Assessments::is_empty"
    )]
    pub assessments: crate::delivery::Assessments,
    /// Non-generated changed files in the manifest that had to be reviewed.
    #[serde(default)]
    pub files_to_review: Vec<String>,
    /// Subset of `files_to_review` that were actually delivered to the reviewer and stated as
    /// reviewed.
    #[serde(default)]
    pub reviewed_files: Vec<String>,
    /// Generated/vendored files named in the manifest (excluded from line-by-line review).
    #[serde(default)]
    pub generated_files: Vec<String>,
    /// Manifest files the reviewer claimed to have reviewed even though no batch containing
    /// them had been delivered; ignored for coverage and recorded as an audit note.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored_unshown_claims: Vec<String>,
}

impl ReviewCoverage {
    /// Computes normalized coverage against `files_to_review` assuming every file in
    /// `files_to_review` was delivered (only manifest hand-written paths count toward coverage;
    /// generated or unknown paths are ignored).
    pub fn from_submission(
        files_to_review: Vec<String>,
        generated_files: Vec<String>,
        claimed_reviewed: &[String],
    ) -> Self {
        let delivered = files_to_review.clone();
        Self::from_delivered_submission(
            files_to_review,
            &delivered,
            generated_files,
            claimed_reviewed,
        )
    }

    /// Computes normalized coverage intersecting `claimed_reviewed` with `delivered_files`.
    /// Any manifest hand-written file claimed by the reviewer that was not in `delivered_files`
    /// is excluded from `reviewed_files` and recorded in `ignored_unshown_claims`.
    pub fn from_delivered_submission(
        files_to_review: Vec<String>,
        delivered_files: &[String],
        generated_files: Vec<String>,
        claimed_reviewed: &[String],
    ) -> Self {
        let required: BTreeSet<String> = files_to_review
            .into_iter()
            .filter_map(|p| normalize_repo_path(&p))
            .collect();
        let delivered: BTreeSet<String> = delivered_files
            .iter()
            .filter_map(|p| normalize_repo_path(p))
            .filter(|p| required.contains(p))
            .collect();
        let generated: BTreeSet<String> = generated_files
            .into_iter()
            .filter_map(|p| normalize_repo_path(&p))
            .collect();
        let mut reviewed = BTreeSet::new();
        let mut ignored_unshown = BTreeSet::new();
        for path in claimed_reviewed
            .iter()
            .filter_map(|p| normalize_repo_path(p))
        {
            if delivered.contains(&path) {
                reviewed.insert(path);
            } else if required.contains(&path) {
                ignored_unshown.insert(path);
            }
        }
        Self {
            assessments: crate::delivery::Assessments::default(),
            files_to_review: required.into_iter().collect(),
            reviewed_files: reviewed.into_iter().collect(),
            generated_files: generated.into_iter().collect(),
            ignored_unshown_claims: ignored_unshown.into_iter().collect(),
        }
    }

    /// Hand-written files in `files_to_review` not present in `reviewed_files`.
    pub fn unreviewed_files(&self) -> Vec<String> {
        let reviewed: BTreeSet<&str> = self.reviewed_files.iter().map(String::as_str).collect();
        self.files_to_review
            .iter()
            .filter(|p| !reviewed.contains(p.as_str()))
            .cloned()
            .collect()
    }

    /// `true` when every non-generated changed file in `files_to_review` was reviewed.
    pub fn is_complete(&self) -> bool {
        self.unreviewed_files().is_empty()
    }
}

/// Plain-words per-judge coverage summary for cards and reports.
pub(crate) fn format_coverage_summary(round: &CouncilRound) -> String {
    if round.judge_coverage.is_empty()
        && round.dropped_judges.is_empty()
        && round.submitted_judges.is_empty()
    {
        return String::new();
    }
    let mut lines = Vec::with_capacity(round.expected_judges.len() + 1);
    if !round.dropped_judges.is_empty() {
        let dropped: Vec<&str> = round
            .dropped_judges
            .iter()
            .map(|d| d.member.as_str())
            .collect();
        lines.push(format!(
            "- Reduced council: proceeded without {} ({} of {} configured judge(s) active)",
            dropped.join(", "),
            round.expected_judges.len(),
            round.configured_judge_count()
        ));
    }
    for (judge, _) in &round.expected_judges {
        let Some(cov) = round.judge_coverage.get(judge) else {
            if round.submitted_judges.contains(judge) {
                lines.push(format!("- @{judge}: no review coverage recorded"));
            }
            continue;
        };
        let gen_note = if cov.generated_files.is_empty() {
            String::new()
        } else {
            format!("; {} generated excluded", cov.generated_files.len())
        };
        let ignored_note = if cov.ignored_unshown_claims.is_empty() {
            String::new()
        } else {
            format!(
                "; ignored unshown claim(s): {}",
                cov.ignored_unshown_claims.join(", ")
            )
        };
        let missing = cov.unreviewed_files();
        if missing.is_empty() {
            lines.push(format!(
                "- @{judge}: reviewed {}/{} hand-written file(s) (complete{gen_note}{ignored_note})",
                cov.reviewed_files.len(),
                cov.files_to_review.len()
            ));
        } else {
            lines.push(format!(
                "- @{judge}: reviewed {}/{} hand-written file(s){gen_note}{ignored_note}; unreviewed: {}",
                cov.reviewed_files.len(),
                cov.files_to_review.len(),
                missing.join(", ")
            ));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_PRIOR_COUNCIL_FINDINGS, MAX_PRIOR_FINDING_TEXT_CHARS, PriorCouncilFinding,
        confirmed_blocking_blind_summary,
    };
    use crate::council::{AuditVerdict, CouncilFinding, CouncilRound, FindingSeverity};
    use crate::ids::{CommitSha, MemberName, RepoId, RunId, TreeOid};
    use crate::scheduler::RunSnapshot;
    use crate::types::{BudgetConfig, ModelFamily, Rigour};

    #[test]
    fn confirmed_blocking_blind_summary_filters_only_confirmed_p0_p1_bounds_count_and_strips_identities()
    -> Result<(), Box<dyn std::error::Error>> {
        let judge = MemberName::parse("judge-secret-1")?;
        let auditor = MemberName::parse("audit-secret-1")?;
        let mut round = CouncilRound::new(
            "council-1".to_owned(),
            CommitSha::parse(&"a".repeat(40))?,
            TreeOid::parse(&"b".repeat(40))?,
            0,
            1,
            vec![(judge.clone(), ModelFamily::Claude)],
            true,
        )?;
        let long_text = "é".repeat(MAX_PRIOR_FINDING_TEXT_CHARS + 50);
        let mk = |id, sev, verdict, summary: &str, note: Option<&str>| CouncilFinding {
            id,
            judge_member: judge.clone(),
            judge_family: ModelFamily::Claude,
            severity: sev,
            file_path: format!("src/f{id}.rs"),
            summary: summary.to_owned(),
            auditor: Some(auditor.clone()),
            audit_verdict: verdict,
            audit_note: note.map(ToOwned::to_owned),
        };
        round.findings.push(mk(
            1,
            FindingSeverity::P0,
            Some(AuditVerdict::Confirmed),
            &long_text,
            Some("  "),
        ));
        round.findings.push(mk(
            2,
            FindingSeverity::P2,
            Some(AuditVerdict::Confirmed),
            "minor style",
            Some("note"),
        ));
        round.findings.push(mk(
            3,
            FindingSeverity::P1,
            Some(AuditVerdict::FalsePositive),
            "fp",
            Some("nope"),
        ));
        round.findings.push(mk(
            4,
            FindingSeverity::P1,
            Some(AuditVerdict::OutOfScope),
            "oos",
            None,
        ));
        round
            .findings
            .push(mk(5, FindingSeverity::P1, None, "unaudited", None));
        for id in 6..=35 {
            round.findings.push(mk(
                id,
                FindingSeverity::P1,
                Some(AuditVerdict::Confirmed),
                &format!("real bug {id}"),
                Some(&long_text),
            ));
        }

        let summary = confirmed_blocking_blind_summary(&round);
        assert_eq!(summary.len(), MAX_PRIOR_COUNCIL_FINDINGS);
        assert_eq!(summary[0].severity, FindingSeverity::P0);
        assert_eq!(summary[0].file_path, "src/f1.rs");
        assert_eq!(
            summary[0].summary.chars().count(),
            MAX_PRIOR_FINDING_TEXT_CHARS
        );
        assert_eq!(summary[0].audit_note, None);
        assert_eq!(summary[1].file_path, "src/f6.rs");
        assert_eq!(
            summary[1].audit_note.as_deref().map(|s| s.chars().count()),
            Some(MAX_PRIOR_FINDING_TEXT_CHARS)
        );
        let serialized = serde_json::to_string(&summary)?;
        for forbidden in ["judge-secret", "audit-secret", "claude", "auditor"] {
            assert!(!serialized.to_ascii_lowercase().contains(forbidden));
        }
        Ok(())
    }

    #[test]
    fn serde_backwards_compat_omits_and_defaults_scope_fields()
    -> Result<(), Box<dyn std::error::Error>> {
        let round = CouncilRound::new(
            "council-1".to_owned(),
            CommitSha::parse(&"a".repeat(40))?,
            TreeOid::parse(&"b".repeat(40))?,
            0,
            1,
            vec![(MemberName::parse("judge-1-1")?, ModelFamily::Claude)],
            true,
        )?;
        let mut round_val = serde_json::to_value(&round)?;
        let round_obj = round_val.as_object_mut().ok_or("round object")?;
        assert!(!round_obj.contains_key("scope_base_sha"));
        let decoded_round: CouncilRound = serde_json::from_value(round_val)?;
        assert_eq!(decoded_round.scope_base_sha, None);

        let snap = RunSnapshot::new(
            RepoId::parse("repo")?,
            RunId::parse("run-1")?,
            Rigour::Standard,
            CommitSha::parse(&"c".repeat(40))?,
            TreeOid::parse(&"d".repeat(40))?,
            vec![ModelFamily::Claude],
            Vec::new(),
            BudgetConfig::default(),
        )?;
        let mut snap_val = serde_json::to_value(&snap)?;
        let snap_obj = snap_val.as_object_mut().ok_or("snap object")?;
        assert!(!snap_obj.contains_key("prev_council_head"));
        assert!(!snap_obj.contains_key("prev_council_findings"));
        let decoded_snap: RunSnapshot = serde_json::from_value(snap_val)?;
        assert_eq!(decoded_snap.prev_council_head, None);
        assert_eq!(decoded_snap.prev_council_findings, Vec::new());

        let finding = PriorCouncilFinding {
            severity: FindingSeverity::P1,
            file_path: "src/x.rs".to_owned(),
            summary: "missing check".to_owned(),
            audit_note: None,
        };
        let f_val = serde_json::to_value(&finding)?;
        assert!(!f_val.as_object().ok_or("obj")?.contains_key("audit_note"));
        assert_eq!(
            serde_json::from_value::<PriorCouncilFinding>(f_val)?,
            finding
        );
        Ok(())
    }
}
