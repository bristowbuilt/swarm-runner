//! Pure-core GitHub domain models, CI rollup calculation, deterministic
//! PR-per-swarm branch & Markdown body builders, and fail-closed input validators.
//!
//! Pure core isolation: zero external I/O, runtime, or transport dependencies.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::core::error::CoreError;

/// Merge strategy accepted by GitHub Pull Request merge API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GitHubMergeMethod {
    Merge,
    #[default]
    Squash,
    Rebase,
}

impl GitHubMergeMethod {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Squash => "squash",
            Self::Rebase => "rebase",
        }
    }
}

/// Review action submitted on a GitHub Pull Request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitHubReviewEvent {
    Approve,
    #[default]
    Comment,
    RequestChanges,
}

impl GitHubReviewEvent {
    /// Converts to the uppercase event identifier required by GitHub REST v3.
    pub const fn as_github_api_event(self) -> &'static str {
        match self {
            Self::Approve => "APPROVE",
            Self::Comment => "COMMENT",
            Self::RequestChanges => "REQUEST_CHANGES",
        }
    }
}

/// Aggregated CI check-run rollup state for a Pull Request head commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiRollupState {
    Passing,
    Failing,
    Pending,
    #[default]
    None,
}

/// Aggregated CI check-run counts and overall state.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CiRollupSummary {
    pub state: CiRollupState,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub pending: usize,
}

/// Normalized GitHub Issue model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubIssue {
    pub number: u64,
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    pub state: String,
    pub html_url: String,
    pub author: String,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub comments_count: u64,
    pub created_at: String,
    pub updated_at: String,
}

/// Normalized GitHub Issue or Pull Request conversation comment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubComment {
    pub id: u64,
    pub author: String,
    pub body: String,
    #[serde(default)]
    pub html_url: Option<String>,
    pub created_at: String,
}

/// Normalized GitHub Pull Request model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubPullRequest {
    pub number: u64,
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    pub state: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub merged: bool,
    #[serde(default)]
    pub mergeable_state: Option<String>,
    pub head_ref: String,
    pub head_sha: String,
    pub base_ref: String,
    pub html_url: String,
    pub author: String,
    #[serde(default)]
    pub additions: u64,
    #[serde(default)]
    pub deletions: u64,
    #[serde(default)]
    pub changed_files: u64,
    pub created_at: String,
    pub updated_at: String,
}

/// Normalized changed file entry for a GitHub Pull Request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubPrFile {
    pub filename: String,
    pub status: String,
    #[serde(default)]
    pub additions: u64,
    #[serde(default)]
    pub deletions: u64,
    #[serde(default)]
    pub patch: Option<String>,
}

/// Normalized GitHub Pull Request review entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubPrReview {
    pub id: u64,
    pub author: String,
    pub state: String,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub submitted_at: Option<String>,
}

/// Normalized GitHub Check Run entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubCheckRun {
    pub id: u64,
    pub name: String,
    pub status: String,
    #[serde(default)]
    pub conclusion: Option<String>,
    #[serde(default)]
    pub html_url: Option<String>,
}

/// Normalized GitHub Actions Workflow Run entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubWorkflowRun {
    pub id: u64,
    pub name: String,
    pub status: String,
    #[serde(default)]
    pub conclusion: Option<String>,
    pub head_branch: String,
    pub html_url: String,
    pub created_at: String,
}

/// Validated request input for creating a GitHub issue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CreateIssueInput {
    pub title: String,
    pub body: Option<String>,
    pub labels: Vec<String>,
}

/// Validated request input for updating a GitHub issue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateIssueInput {
    pub number: u64,
    pub title: Option<String>,
    pub body: Option<String>,
    pub state: Option<String>,
    pub labels: Option<Vec<String>>,
}

/// Validated request input for creating a GitHub Pull Request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CreatePrInput {
    pub title: String,
    pub body: Option<String>,
    pub head: String,
    pub base: String,
    pub draft: bool,
}

/// Validated request input for submitting a Pull Request review.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubmitReviewInput {
    pub number: u64,
    pub event: GitHubReviewEvent,
    pub body: Option<String>,
}

/// Validated request input for merging a GitHub Pull Request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MergePrInput {
    pub number: u64,
    pub method: GitHubMergeMethod,
    pub commit_title: Option<String>,
    pub commit_message: Option<String>,
}

/// Summarizes GitHub Check Runs into a deterministic rollup status and counts.
pub fn summarize_ci_checks(checks: &[GitHubCheckRun]) -> CiRollupSummary {
    let (mut passed, mut failed, mut pending) = (0usize, 0usize, 0usize);
    for check in checks {
        match (check.status.as_str(), check.conclusion.as_deref()) {
            ("queued" | "in_progress", _) => pending += 1,
            (_, Some("failure" | "timed_out" | "cancelled" | "action_required")) => failed += 1,
            (_, Some("success" | "neutral" | "skipped")) => passed += 1,
            _ => pending += 1,
        }
    }
    let state = if failed > 0 {
        CiRollupState::Failing
    } else if pending > 0 {
        CiRollupState::Pending
    } else if passed > 0 {
        CiRollupState::Passing
    } else {
        CiRollupState::None
    };
    CiRollupSummary {
        state,
        total: checks.len(),
        passed,
        failed,
        pending,
    }
}

/// Builds a deterministic, safe, bounded git branch name under `swarm/` for a run.
pub fn build_swarm_pr_branch(run_id: &str, title: &str) -> String {
    let raw_id = sanitize_branch_segment(run_id, 48);
    let id_part = if raw_id.is_empty() {
        format!("run-{:08x}", fnv1a_u32(run_id.as_bytes()))
    } else if raw_id.len() == 48 && run_id.len() > 48 {
        format!("{}-{:08x}", &raw_id[..39], fnv1a_u32(run_id.as_bytes()))
    } else {
        raw_id
    };
    let prefix = format!("swarm/{id_part}");
    let remaining = 100usize.saturating_sub(prefix.len() + 1);
    let title_part = if remaining >= 3 {
        sanitize_branch_segment(title, remaining)
    } else {
        String::new()
    };
    if title_part.is_empty() {
        prefix
    } else {
        format!("{prefix}-{title_part}")
    }
}

/// Builds deterministic Markdown Pull Request body containing title, run id,
/// summary, and `Closes #<n>` trailers for every linked issue number.
pub fn build_swarm_pr_body(
    title: &str,
    run_id: &str,
    summary: &str,
    linked_issue_numbers: &[u64],
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "## {}\n", title.trim());
    let _ = writeln!(
        out,
        "Automated pull request created by **swarm-runner** for run `{}`.\n",
        run_id.trim()
    );
    let _ = writeln!(out, "### Summary\n{}", summary.trim());
    let mut unique_issues: Vec<u64> = Vec::new();
    for &num in linked_issue_numbers {
        if num > 0 && !unique_issues.contains(&num) {
            unique_issues.push(num);
        }
    }
    if !unique_issues.is_empty() {
        let _ = writeln!(out, "\n### Linked Issues");
        for num in unique_issues {
            let _ = writeln!(out, "Closes #{num}");
        }
    }
    out.trim_end().to_owned()
}

/// Builds a deterministic Markdown Pull Request body combining [`build_swarm_pr_body`] with
/// optional compact Council Scorecard and Jev Routing summary sections, redacting secrets and
/// omitting raw `.swarm/` paths.
pub fn build_swarm_pr_body_with_reports(
    title: &str,
    run_id: &str,
    summary: &str,
    linked_issue_numbers: &[u64],
    council: Option<&crate::core::council::CouncilRunSummary>,
    jev: Option<&crate::core::jev::JevStatusSummary>,
    secrets: &[String],
) -> String {
    let mut body = build_swarm_pr_body(title, run_id, summary, linked_issue_numbers);
    if let Some(council_summary) = council {
        let md = crate::core::council::format_council_pr_summary(council_summary, secrets);
        if !md.is_empty() {
            body.push_str("\n\n");
            body.push_str(&md);
        }
    }
    if let Some(jev_summary) = jev {
        let md = crate::core::jev::format_jev_pr_summary(jev_summary, secrets);
        if !md.is_empty() {
            body.push_str("\n\n");
            body.push_str(&md);
        }
    }
    crate::core::jev::sanitize_report_markdown(body.trim_end(), secrets)
}

fn invalid(msg: impl Into<String>) -> CoreError {
    CoreError::InvalidConfig(msg.into())
}

fn validate_opt_non_blank(field: &str, value: Option<&str>) -> Result<(), CoreError> {
    if value.is_some_and(|v| v.trim().is_empty()) {
        return Err(invalid(format!("GitHub {field} must not be blank")));
    }
    Ok(())
}

/// Validates a create-issue payload, failing closed on blank title or blank optional body/labels.
pub fn validate_create_issue(input: &CreateIssueInput) -> Result<(), CoreError> {
    if input.title.trim().is_empty() {
        return Err(invalid("GitHub issue title must not be empty"));
    }
    validate_opt_non_blank("issue body", input.body.as_deref())?;
    if input.labels.iter().any(|l| l.trim().is_empty()) {
        return Err(invalid("GitHub issue labels must not be empty"));
    }
    Ok(())
}

/// Validates an update-issue payload, failing closed on `number == 0`, blank fields, or invalid state.
pub fn validate_update_issue(input: &UpdateIssueInput) -> Result<(), CoreError> {
    if input.number == 0 {
        return Err(invalid("GitHub issue number must be greater than 0"));
    }
    validate_opt_non_blank("issue title", input.title.as_deref())?;
    validate_opt_non_blank("issue body", input.body.as_deref())?;
    if let Some(state) = input.state.as_deref()
        && !matches!(state, "open" | "closed")
    {
        return Err(invalid(format!("invalid GitHub issue state '{state}'")));
    }
    if input
        .labels
        .as_ref()
        .is_some_and(|ls| ls.iter().any(|l| l.trim().is_empty()))
    {
        return Err(invalid("GitHub issue labels must not be empty"));
    }
    if input.title.is_none()
        && input.body.is_none()
        && input.state.is_none()
        && input.labels.is_none()
    {
        return Err(invalid("issue update must specify at least one field"));
    }
    Ok(())
}

/// Validates a create-PR payload, failing closed on blank title/head/base or identical head/base.
pub fn validate_create_pr(input: &CreatePrInput) -> Result<(), CoreError> {
    if input.title.trim().is_empty() {
        return Err(invalid("GitHub pull request title must not be empty"));
    }
    validate_opt_non_blank("pull request body", input.body.as_deref())?;
    let (head, base) = (input.head.trim(), input.base.trim());
    if head.is_empty() || base.is_empty() {
        return Err(invalid("GitHub pull request head and base are required"));
    }
    if head == base {
        return Err(invalid(format!("PR head and base must differ ('{head}')")));
    }
    Ok(())
}

/// Validates a PR review submission, requiring a non-empty body for `comment` and `request_changes`.
pub fn validate_submit_review(input: &SubmitReviewInput) -> Result<(), CoreError> {
    if input.number == 0 {
        return Err(invalid("GitHub pull request number must be greater than 0"));
    }
    match input.event {
        GitHubReviewEvent::Approve => validate_opt_non_blank("review body", input.body.as_deref()),
        GitHubReviewEvent::Comment | GitHubReviewEvent::RequestChanges => {
            if input.body.as_deref().is_none_or(|b| b.trim().is_empty()) {
                return Err(invalid("review body is required for this review event"));
            }
            Ok(())
        }
    }
}

/// Validates a PR merge request, failing closed on `number == 0` or blank optional commit fields.
pub fn validate_merge_pr(input: &MergePrInput) -> Result<(), CoreError> {
    if input.number == 0 {
        return Err(invalid("GitHub pull request number must be greater than 0"));
    }
    validate_opt_non_blank("commit_title", input.commit_title.as_deref())?;
    validate_opt_non_blank("commit_message", input.commit_message.as_deref())
}

/// Validates a non-empty comment body.
pub fn validate_comment_body(body: &str) -> Result<(), CoreError> {
    if body.trim().is_empty() {
        return Err(invalid("comment body must not be empty"));
    }
    Ok(())
}

/// Validates a safe git branch name for manual push-pr requests.
pub fn validate_safe_branch_name(branch: &str) -> Result<(), CoreError> {
    let b = branch.trim();
    let bad = b.is_empty()
        || b.len() > 200
        || b.starts_with(['/', '.', '-'])
        || b.ends_with(['/', '.'])
        || b.contains("..")
        || b.contains("//")
        || b.contains("@{")
        || b.rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("lock"))
        || b.chars().any(|c| c.is_control() || c.is_whitespace())
        || b.bytes()
            .any(|c| matches!(c, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\'));
    if bad {
        return Err(invalid(format!("invalid git branch name '{branch}'")));
    }
    Ok(())
}

fn sanitize_branch_segment(raw: &str, max_len: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_len));
    let mut prev_sep = false;
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            if out.len() >= max_len {
                break;
            }
            out.push(lower);
            prev_sep = false;
        } else if !prev_sep && !out.is_empty() {
            if out.len() + 1 >= max_len {
                break;
            }
            out.push('-');
            prev_sep = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn fnv1a_u32(bytes: &[u8]) -> u32 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    u32::try_from(hash & 0xffff_ffff).unwrap_or(0)
}
