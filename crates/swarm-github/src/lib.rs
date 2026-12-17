//! GitHub integration for `swarm-runner` v2, decoupled from the engine.
//!
//! * [`PrLandingService`] pushes a finished run's `swarm/<run-id>` branch and opens (or
//!   refreshes) its pull request.
//! * [`PrBabysitterService`] watches a PR until it is ready, merged, closed or out of fix
//!   rounds, repairing failing CI, review threads and merge conflicts in an isolated worktree.
//!   It never merges: [`PrAction::ReadyToMerge`] only stops the watch and hands back to a human.
//! * [`policy::evaluate_pr_state`] is the pure decision table both rely on.
//!
//! Every `gh` and `git` subprocess runs non-interactively (`stdin` null, prompts disabled).

#![forbid(unsafe_code)]

mod babysit;
mod client;
mod error;
mod gh;
mod git;
mod landing;
mod mock;
pub mod policy;
mod remediate;

pub use babysit::{DEFAULT_POST_PUSH_GRACE, PrBabysitterService, RemediationAgent};
pub use client::{
    CiCheckSummary, CreatePrRequest, GithubClient, MergeableState, PrDetails, PrState,
    PullRequestInfo, ReviewThreadSummary,
};
pub use error::GithubError;
pub use gh::{GhCliClient, parse_pr_view, parse_review_threads};
pub use landing::{JudgeCoverageSummary, PrLandingService, RunPrSummary, render_pr_body};
pub use mock::MockGithubClient;
pub use policy::{PrAction, PrWatchSnapshot, evaluate_pr_state};
pub use swarm_drivers::BoxFuture;
