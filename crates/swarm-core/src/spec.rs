use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::ids::{CommitSha, MemberName, SpecId, TicketId};
use crate::paths::normalize_repo_path;
use crate::types::RoleId;

/// Verdict for one axis of the 3-point cross-family spec review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CriterionVerdict {
    Pass,
    Revise(String),
}

impl CriterionVerdict {
    pub const fn is_pass(&self) -> bool {
        matches!(self, Self::Pass)
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Pass => None,
            Self::Revise(reason) => Some(reason.as_str()),
        }
    }
}

/// Mandatory 3-point verdict submitted by `@verifier(SpecReview)` before a spec locks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecVerdict {
    pub correctness: CriterionVerdict,
    pub simplicity: CriterionVerdict,
    pub scope_fit: CriterionVerdict,
    pub reviewer: MemberName,
    pub reviewed_at_utc: String,
}

impl SpecVerdict {
    pub const fn all_pass(&self) -> bool {
        self.correctness.is_pass() && self.simplicity.is_pass() && self.scope_fit.is_pass()
    }

    pub fn revision_reasons(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(reason) = self.correctness.reason() {
            out.push(format!("correctness: {reason}"));
        }
        if let Some(reason) = self.simplicity.reason() {
            out.push(format!("simplicity: {reason}"));
        }
        if let Some(reason) = self.scope_fit.reason() {
            out.push(format!("scope_fit: {reason}"));
        }
        out
    }
}

/// Lifecycle state of a specification artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpecState {
    Draft,
    Reviewing,
    Locked,
    Superseded,
}

/// Mechanical red-test + anti-hollow evidence gathered before `@verifier(SpecReview)` runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedTestEvidence {
    pub compiled: bool,
    pub total_tests: u32,
    pub failed_tests: u32,
    pub non_hollow: bool,
    pub detail: String,
}

impl RedTestEvidence {
    pub const fn is_valid_red_test(&self) -> bool {
        self.compiled && self.total_tests > 0 && self.failed_tests > 0 && self.non_hollow
    }
}

/// Persisted PDD specification record enforcing `SpecAuthor != Verifier != Builder`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecRecord {
    pub id: SpecId,
    pub ticket_id: TicketId,
    pub version: u32,
    pub author: MemberName,
    pub commit_sha: CommitSha,
    pub test_paths: Vec<String>,
    pub non_goals: Vec<String>,
    pub locked_hashes: BTreeMap<String, String>,
    pub state: SpecState,
    pub red_test: Option<RedTestEvidence>,
    pub verdict: Option<SpecVerdict>,
}

impl SpecRecord {
    pub fn new_draft(
        id: SpecId,
        ticket_id: TicketId,
        version: u32,
        author: MemberName,
        commit_sha: CommitSha,
        test_paths: &[String],
        non_goals: Vec<String>,
    ) -> Result<Self, CoreError> {
        let normalized = normalize_test_paths(test_paths)?;
        Ok(Self {
            id,
            ticket_id,
            version,
            author,
            commit_sha,
            test_paths: normalized,
            non_goals,
            locked_hashes: BTreeMap::new(),
            state: SpecState::Draft,
            red_test: None,
            verdict: None,
        })
    }

    /// Transitions `Draft -> Reviewing` only when mechanical red-test evidence is valid.
    pub fn record_red_test(&mut self, evidence: RedTestEvidence) -> Result<(), CoreError> {
        if self.state != SpecState::Draft {
            return Err(CoreError::InvalidTransition {
                from: format!("{:?}", self.state),
                event: "record_red_test".to_owned(),
                reason: "red-test evidence is only accepted for Draft specs".to_owned(),
            });
        }
        let valid = evidence.is_valid_red_test();
        let detail = evidence.detail.clone();
        self.red_test = Some(evidence);
        if !valid {
            return Err(CoreError::SpecNotLocked(format!(
                "spec '{}' failed mechanical red-test check: {detail}",
                self.id
            )));
        }
        self.state = SpecState::Reviewing;
        Ok(())
    }

    /// Records the 3-point `@verifier(SpecReview)` verdict, enforcing role separation.
    pub fn record_verdict(
        &mut self,
        verdict: SpecVerdict,
        builders: &[MemberName],
    ) -> Result<(), CoreError> {
        if self.state != SpecState::Reviewing {
            return Err(CoreError::InvalidTransition {
                from: format!("{:?}", self.state),
                event: "record_verdict".to_owned(),
                reason: "spec verdict requires SpecState::Reviewing".to_owned(),
            });
        }
        if verdict.reviewer == self.author {
            return Err(CoreError::RoleConflict {
                member: verdict.reviewer.as_str().to_owned(),
                existing: RoleId::SpecAuthor.as_str().to_owned(),
                attempted: RoleId::Verifier.as_str().to_owned(),
            });
        }
        if builders.contains(&verdict.reviewer) {
            return Err(CoreError::RoleConflict {
                member: verdict.reviewer.as_str().to_owned(),
                existing: RoleId::Builder.as_str().to_owned(),
                attempted: RoleId::Verifier.as_str().to_owned(),
            });
        }
        self.verdict = Some(verdict);
        Ok(())
    }

    /// Locks the spec at exact content hashes once red-test evidence and all 3 verdict axes pass.
    pub fn lock(&mut self, file_hashes: BTreeMap<String, String>) -> Result<(), CoreError> {
        if self.state != SpecState::Reviewing {
            return Err(CoreError::SpecNotLocked(format!(
                "spec '{}' must be in Reviewing state before lock",
                self.id
            )));
        }
        if !self
            .red_test
            .as_ref()
            .is_some_and(RedTestEvidence::is_valid_red_test)
        {
            return Err(CoreError::SpecNotLocked(format!(
                "spec '{}' lacks valid red-test evidence",
                self.id
            )));
        }
        if !self.verdict.as_ref().is_some_and(SpecVerdict::all_pass) {
            return Err(CoreError::SpecNotLocked(format!(
                "spec '{}' requires all 3 SpecVerdict criteria to Pass",
                self.id
            )));
        }
        for path in &self.test_paths {
            let valid_hash = file_hashes
                .get(path)
                .is_some_and(|hash| !hash.trim().is_empty());
            if !valid_hash {
                return Err(CoreError::SpecNotLocked(format!(
                    "spec '{}' missing locked file hash for '{path}'",
                    self.id
                )));
            }
        }
        self.locked_hashes = file_hashes;
        self.state = SpecState::Locked;
        Ok(())
    }

    /// Validates that `builder` is distinct from both the spec author and spec reviewer.
    pub fn validate_builder_assignment(&self, builder: &MemberName) -> Result<(), CoreError> {
        if builder == &self.author {
            return Err(CoreError::RoleConflict {
                member: builder.as_str().to_owned(),
                existing: RoleId::SpecAuthor.as_str().to_owned(),
                attempted: RoleId::Builder.as_str().to_owned(),
            });
        }
        if self
            .verdict
            .as_ref()
            .is_some_and(|v| &v.reviewer == builder)
        {
            return Err(CoreError::RoleConflict {
                member: builder.as_str().to_owned(),
                existing: RoleId::Verifier.as_str().to_owned(),
                attempted: RoleId::Builder.as_str().to_owned(),
            });
        }
        Ok(())
    }

    pub fn supersede(&mut self) {
        self.state = SpecState::Superseded;
    }
}

/// Deterministic anti-hollow check on test source files.
pub fn check_non_hollow_test_source(path: &str, source: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("spec test path must not be empty".to_owned());
    }
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Err(format!("spec test file '{path}' is empty"));
    }

    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    let has_assertion = [
        "assert",
        "expect(",
        ".should",
        "check(",
        "prop_assert",
        "verify(",
    ]
    .iter()
    .any(|tok| trimmed.contains(tok));

    if !has_assertion {
        return Err(format!(
            "spec test file '{path}' contains no observable assertion"
        ));
    }

    let stripped_tautologies = compact
        .replace("assert!(true)", "")
        .replace("assert_eq!(1,1)", "")
        .replace("assert_eq!(true,true)", "")
        .replace("expect(true).toBe(true)", "");

    let still_has_assertion = [
        "assert",
        "expect(",
        ".should",
        "check(",
        "prop_assert",
        "verify(",
    ]
    .iter()
    .any(|tok| stripped_tautologies.contains(tok));

    if !still_has_assertion {
        return Err(format!(
            "spec test file '{path}' contains only trivial tautology assertions"
        ));
    }

    Ok(())
}

fn normalize_test_paths(test_paths: &[String]) -> Result<Vec<String>, CoreError> {
    if test_paths.is_empty() {
        return Err(CoreError::InvalidConfig(
            "spec submission must include at least one test_path".to_owned(),
        ));
    }
    let mut out = Vec::with_capacity(test_paths.len());
    for raw in test_paths {
        let Some(norm) = normalize_repo_path(raw) else {
            return Err(CoreError::OwnedPathViolation {
                path: raw.clone(),
                reason: "invalid repo-relative test_path".to_owned(),
            });
        };
        if !out.contains(&norm) {
            out.push(norm);
        }
    }
    Ok(out)
}
