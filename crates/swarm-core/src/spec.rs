use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::ids::{CommitSha, MemberName, SpecId, TicketId};
use crate::paths::normalize_repo_path;
use crate::types::RoleId;

pub use crate::hollow::check_non_hollow_test_source;
pub use crate::spec_exceptions::{SpecException, expected_locks};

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
    /// Git blob OIDs pinned at `lock()` for each path in `test_paths`.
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
            return Err(CoreError::invalid_transition(
                format!("{:?}", self.state),
                "record_red_test",
                "red-test evidence is only accepted for Draft specs",
            ));
        }
        if !evidence.is_valid_red_test() {
            return Err(CoreError::SpecNotLocked(format!(
                "spec '{}' failed mechanical red-test check: {}",
                self.id, evidence.detail
            )));
        }
        self.red_test = Some(evidence);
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
            return Err(CoreError::invalid_transition(
                format!("{:?}", self.state),
                "record_verdict",
                "spec verdict requires SpecState::Reviewing",
            ));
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

    /// Locks the spec at exact git blob OIDs once red-test evidence and all 3 verdict axes pass.
    pub fn lock(&mut self, file_hashes: &BTreeMap<String, String>) -> Result<(), CoreError> {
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

        let normalized_hashes = normalize_hash_map(file_hashes)?;
        for key in normalized_hashes.keys() {
            if !self.test_paths.contains(key) {
                return Err(CoreError::SpecNotLocked(format!(
                    "spec '{}' received unexpected hash for non-spec path '{key}'",
                    self.id
                )));
            }
        }
        for path in &self.test_paths {
            let valid_hash = normalized_hashes
                .get(path)
                .is_some_and(|hash| !hash.trim().is_empty());
            if !valid_hash {
                return Err(CoreError::SpecNotLocked(format!(
                    "spec '{}' missing locked file hash for '{path}'",
                    self.id
                )));
            }
        }

        self.locked_hashes = normalized_hashes;
        self.state = SpecState::Locked;
        Ok(())
    }

    /// Verifies that every locked spec file still matches its locked blob OID.
    pub fn verify_locked_hashes(
        &self,
        actual_hashes: &BTreeMap<String, String>,
    ) -> Result<(), Vec<String>> {
        self.verify_expected_hashes(&self.lock_states(), actual_hashes)
    }

    /// Each locked path with the blob it was locked at.
    pub(crate) fn lock_states(&self) -> BTreeMap<String, Option<String>> {
        self.locked_hashes
            .iter()
            .map(|(path, oid)| (path.clone(), Some(oid.clone())))
            .collect()
    }

    /// Verifies every path of `expected` (see `expected_locks`): its blob OID, or absence.
    pub fn verify_expected_hashes(
        &self,
        expected: &BTreeMap<String, Option<String>>,
        actual_hashes: &BTreeMap<String, String>,
    ) -> Result<(), Vec<String>> {
        if self.state != SpecState::Locked {
            return Ok(());
        }
        let mut normalized_actual = BTreeMap::new();
        for (raw_path, hash) in actual_hashes {
            if let Some(norm) = normalize_repo_path(raw_path) {
                normalized_actual.insert(norm, hash);
            }
        }
        let mut violations = Vec::new();
        for (path, allowed) in expected {
            let actual = normalized_actual.get(path).copied();
            if actual == allowed.as_ref() {
                continue;
            }
            let approved_change = self.locked_hashes.get(path) != allowed.as_ref();
            let what = match (allowed, actual) {
                (None, _) => "restored after its approved removal",
                (Some(_), None) => "missing hash",
                (Some(_), Some(_)) if approved_change => "modified after its approved exception",
                (Some(_), Some(_)) => "modified after lock",
            };
            violations.push(format!("{path} ({what})"));
        }
        if violations.is_empty() {
            Ok(())
        } else {
            Err(violations)
        }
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

fn normalize_hash_map(
    hashes: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, CoreError> {
    let mut out = BTreeMap::new();
    for (raw_path, hash) in hashes {
        let Some(norm) = normalize_repo_path(raw_path) else {
            return Err(CoreError::OwnedPathViolation {
                path: raw_path.clone(),
                reason: "invalid repo-relative path in locked file hashes".to_owned(),
            });
        };
        out.insert(norm, hash.clone());
    }
    Ok(out)
}
