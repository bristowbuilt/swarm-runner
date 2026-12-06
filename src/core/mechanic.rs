use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::core::error::CoreError;
use crate::core::pdd::matches_simple_glob;

/// Default maximum files a single Mechanic quick-tweak may modify before escalating to a full swarm.
pub const MAX_MECHANIC_FILES: usize = 8;

/// Lifecycle state of an Advisor-dispatched Mechanic quick-tweak run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MechanicStatus {
    Running,
    Merged,
    NoChanges,
    CheckFailed,
    ScopeExceeded,
    MergeConflict,
    Failed,
    Reverted,
}

impl MechanicStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Merged => "merged",
            Self::NoChanges => "no_changes",
            Self::CheckFailed => "check_failed",
            Self::ScopeExceeded => "scope_exceeded",
            Self::MergeConflict => "merge_conflict",
            Self::Failed => "failed",
            Self::Reverted => "reverted",
        }
    }
}

/// Persisted record for a single Advisor Mechanic quick-tweak run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MechanicRun {
    pub id: String,
    pub title: String,
    pub instructions: String,
    pub status: MechanicStatus,
    pub base_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revert_sha: Option<String>,
    #[serde(default)]
    pub files_changed: Vec<String>,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub check_passed: bool,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub created_at_utc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_utc: Option<String>,
}

/// Validates a Mechanic quick-tweak request before creating any worktree or running a turn.
pub fn validate_mechanic_request(
    title: &str,
    instructions: &str,
    allowed_paths: &[String],
) -> Result<(), CoreError> {
    if title.trim().is_empty() {
        return Err(CoreError::InvalidConfig(
            "mechanic title must not be empty".to_owned(),
        ));
    }
    if instructions.trim().is_empty() {
        return Err(CoreError::InvalidConfig(
            "mechanic instructions must not be empty".to_owned(),
        ));
    }
    for raw in allowed_paths {
        let norm = raw.trim().replace('\\', "/");
        if norm.is_empty()
            || norm.starts_with('/')
            || norm.split('/').any(|seg| seg == "..")
            || norm.chars().any(char::is_control)
        {
            return Err(CoreError::InvalidConfig(format!(
                "invalid mechanic allowed_paths pattern '{raw}': must be a clean relative path or glob"
            )));
        }
    }
    Ok(())
}

/// Validates that the files modified by the Mechanic stay within the quick-tweak file budget
/// and any explicit `allowed_paths` fence.
pub fn validate_mechanic_scope(
    changed_files: &[String],
    allowed_paths: &[String],
    max_files: usize,
) -> Result<(), CoreError> {
    if changed_files.len() > max_files {
        return Err(CoreError::InvalidConfig(format!(
            "mechanic edited {} files (max {max_files}); escalate to a full swarm brief instead",
            changed_files.len()
        )));
    }
    if !allowed_paths.is_empty() {
        let mut outside = Vec::new();
        for file in changed_files {
            let norm_file = file.trim().replace('\\', "/");
            let norm_file = norm_file.trim_start_matches("./");
            let permitted = allowed_paths.iter().any(|pat| {
                let norm_pat = pat.trim().replace('\\', "/");
                let norm_pat = norm_pat.trim_start_matches("./");
                matches_simple_glob(norm_pat, norm_file)
            });
            if !permitted {
                outside.push(file.clone());
            }
        }
        if !outside.is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "mechanic edited files outside allowed_paths: {}",
                outside.join(", ")
            )));
        }
    }
    Ok(())
}

/// Composes the focused system + task prompt for a single Mechanic worktree turn.
pub fn compose_mechanic_prompt(
    repo_name: &str,
    title: &str,
    instructions: &str,
    allowed_paths: &[String],
    advisor_memory: &str,
    role_persona: &str,
    jig_hints: &[String],
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Mechanic for `{repo_name}`\n");
    out.push_str(role_persona.trim());
    out.push_str("\n\n## Task\n");
    let _ = writeln!(out, "**Title:** {}", title.trim());
    let _ = writeln!(out, "\n{}", instructions.trim());

    let _ = writeln!(
        out,
        "\n## Limit\nChange at most {MAX_MECHANIC_FILES} files."
    );
    if !allowed_paths.is_empty() {
        out.push_str("Edit only files that match these paths:\n");
        for p in allowed_paths {
            let _ = writeln!(out, "- `{}`", p.trim());
        }
    }

    if !advisor_memory.trim().is_empty() {
        out.push_str("\n## Repository notes\n");
        out.push_str(advisor_memory.trim());
        out.push('\n');
    }

    if !jig_hints.is_empty() {
        out.push_str("\n## Checks for this project\n");
        out.push_str(&jig_hints.join("\n\n"));
        out.push('\n');
    }

    out
}
