//! Typed pull-request DTOs and the object-safe [`GithubClient`] port.

use std::path::Path;

use serde::{Deserialize, Serialize};
use swarm_drivers::BoxFuture;

use crate::error::GithubError;

/// Lifecycle state of a pull request (`gh` reports `OPEN` / `CLOSED` / `MERGED`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PrState {
    Open,
    Closed,
    Merged,
}

/// GitHub's mergeability verdict; anything it has not computed yet is `Unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MergeableState {
    Mergeable,
    Conflicting,
    #[default]
    #[serde(other)]
    Unknown,
}

/// Core fields of one pull request. Deserializes from `gh pr view --json` names as well.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestInfo {
    pub number: u64,
    pub url: String,
    pub title: String,
    pub state: PrState,
    #[serde(alias = "headRefName")]
    pub head_ref: String,
    #[serde(alias = "baseRefName")]
    pub base_ref: String,
    #[serde(alias = "headRefOid")]
    pub head_sha: String,
    #[serde(default)]
    pub mergeable: MergeableState,
    #[serde(alias = "isDraft", default)]
    pub is_draft: bool,
}

/// One CI check on the PR head. `status` is lowercase (`completed`, `in_progress`, `queued`,
/// `pending`, ...); `conclusion` is lowercase and set once the check completed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiCheckSummary {
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub details_url: Option<String>,
}

/// One review thread: its first comment's author and the whole conversation as `body`.
/// `trusted` holds when every comment's author is the repository's `OWNER`, a `MEMBER` of
/// its organization or a `COLLABORATOR` (public PRs take comments from anyone).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewThreadSummary {
    pub id: String,
    pub path: String,
    pub line: Option<u32>,
    pub author: String,
    pub body: String,
    pub is_resolved: bool,
    pub is_outdated: bool,
    #[serde(default)]
    pub trusted: bool,
}

/// Everything the babysitter needs to decide its next move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrDetails {
    pub info: PullRequestInfo,
    pub checks: Vec<CiCheckSummary>,
    pub review_threads: Vec<ReviewThreadSummary>,
    pub reviews_approved_count: u32,
    pub reviews_changes_requested_count: u32,
}

/// Input of [`GithubClient::create_pr`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatePrRequest {
    pub head_branch: String,
    pub base_branch: String,
    pub title: String,
    pub body: String,
    pub draft: bool,
}

/// GitHub operations used by landing and babysitting. Object safe, so services hold
/// `Arc<dyn GithubClient>`. `repo_path` is the owner's checkout; the GitHub repository is the
/// one its `origin` points at. There is deliberately no merge operation.
pub trait GithubClient: Send + Sync {
    /// Fails with [`GithubError::NotAuthenticated`] unless GitHub calls can be made.
    fn check_auth<'a>(&'a self, repo_path: &'a Path) -> BoxFuture<'a, Result<(), GithubError>>;

    /// The open PR whose head is `head_branch`, if any.
    fn find_open_pr<'a>(
        &'a self,
        repo_path: &'a Path,
        head_branch: &'a str,
    ) -> BoxFuture<'a, Result<Option<PullRequestInfo>, GithubError>>;

    fn create_pr<'a>(
        &'a self,
        repo_path: &'a Path,
        req: &'a CreatePrRequest,
    ) -> BoxFuture<'a, Result<PullRequestInfo, GithubError>>;

    /// Replaces the PR's title and body.
    fn update_pr_body<'a>(
        &'a self,
        repo_path: &'a Path,
        pr_number: u64,
        title: &'a str,
        body: &'a str,
    ) -> BoxFuture<'a, Result<(), GithubError>>;

    fn get_pr<'a>(
        &'a self,
        repo_path: &'a Path,
        pr_number: u64,
    ) -> BoxFuture<'a, Result<PrDetails, GithubError>>;

    /// The failed-step log tail of `check_name` on the PR head (or a pointer to where it is).
    fn fetch_failing_check_logs<'a>(
        &'a self,
        repo_path: &'a Path,
        pr_number: u64,
        check_name: &'a str,
    ) -> BoxFuture<'a, Result<String, GithubError>>;

    fn post_pr_comment<'a>(
        &'a self,
        repo_path: &'a Path,
        pr_number: u64,
        body: &'a str,
    ) -> BoxFuture<'a, Result<(), GithubError>>;
}
