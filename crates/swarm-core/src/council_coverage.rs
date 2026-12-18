//! File-level review coverage tracking for reviewer turns and blind council judges.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::paths::normalize_repo_path;

/// File-level review coverage for one reviewer turn or one blind judge across its turns.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewCoverage {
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
