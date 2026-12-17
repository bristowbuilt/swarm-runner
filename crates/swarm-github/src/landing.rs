//! Lands a completed run as a GitHub pull request: push `swarm/<run-id>` and open or refresh
//! the PR. Opening a PR does not stamp the run applied: that happens on a local apply or merge.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use swarm_core::ports::DomainEvent;
use swarm_core::scheduler::RunState;
use swarm_core::types::Rigour;
use swarm_store::{HubRunEntry, HubStore};

use crate::client::{CreatePrRequest, GithubClient, PullRequestInfo};
use crate::error::GithubError;
use crate::git::{Git, check_branch, push};

/// What the PR body reports about a run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunPrSummary {
    pub goal: String,
    pub rigour: Rigour,
    pub ticket_count: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: Option<f64>,
    /// The blind council ran with one model family only.
    pub degraded_single_family: bool,
    /// Audit notes on council adjustments (reduced council, owner cross-family overrides).
    #[serde(default)]
    pub council_notes: Vec<String>,
    /// Gate codes waived by an owner decision or the CLI, for audit.
    pub waived_gates: Vec<String>,
}

impl RunPrSummary {
    /// Goal, rigour and spend from the hub row; the rest from the caller.
    pub fn from_run(run: &HubRunEntry, ticket_count: usize, degraded_single_family: bool) -> Self {
        Self {
            goal: run.goal.clone(),
            rigour: run.rigour,
            ticket_count,
            input_tokens: run.total_input_tokens,
            output_tokens: run.total_output_tokens,
            cost_usd: run.total_cost_usd,
            degraded_single_family,
            council_notes: Vec::new(),
            waived_gates: Vec::new(),
        }
    }
}

/// The PR description: a short Markdown report of the run.
pub fn render_pr_body(summary: &RunPrSummary) -> String {
    let mut out = String::from("## swarm-runner run\n\n");
    if summary.degraded_single_family {
        out.push_str(
            "> [!WARNING]\n> **Single-Family Blind Review**: the blind council used one model \
             family only, so its verdicts are not independent.\n\n",
        );
    }
    if !summary.council_notes.is_empty() {
        out.push_str("> [!WARNING]\n> **Council adjustments:**\n");
        for note in &summary.council_notes {
            let _ = writeln!(out, "> - {note}");
        }
        out.push('\n');
    }
    let goal = summary.goal.trim();
    let _ = writeln!(out, "**Goal:** {goal}\n");
    let cost = summary
        .cost_usd
        .map_or_else(|| "unknown".to_owned(), |c| format!("${c:.2}"));
    let _ = writeln!(out, "| Rigour | Tickets | Tokens (in / out) | Cost |");
    let _ = writeln!(out, "| --- | --- | --- | --- |");
    let _ = writeln!(
        out,
        "| {} | {} | {} / {} | {cost} |",
        summary.rigour.as_str(),
        summary.ticket_count,
        summary.input_tokens,
        summary.output_tokens,
    );
    if !summary.waived_gates.is_empty() {
        out.push_str("\n### Waived gates\n\n");
        for gate in &summary.waived_gates {
            let _ = writeln!(out, "- `{gate}`");
        }
    }
    out.push_str("\n_Opened by swarm-runner. It never merges: review and merge it yourself._\n");
    out
}

/// Pushes finished runs to `origin` and keeps exactly one open PR per run branch.
#[derive(Clone)]
pub struct PrLandingService {
    hub: HubStore,
    client: Arc<dyn GithubClient>,
}

impl std::fmt::Debug for PrLandingService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrLandingService").finish_non_exhaustive()
    }
}

impl PrLandingService {
    pub fn new(hub: HubStore, client: Arc<dyn GithubClient>) -> Self {
        Self { hub, client }
    }

    /// Pushes `run.run_branch` to `origin` and opens its PR (or refreshes the open one's title
    /// and body). Safe to repeat: it never opens a second PR.
    pub async fn land_run_as_pr(
        &self,
        repo_path: &Path,
        run: &HubRunEntry,
        summary: &RunPrSummary,
        draft: bool,
    ) -> Result<PullRequestInfo, GithubError> {
        if run.state != RunState::Completed {
            return Err(GithubError::InvalidState(format!(
                "run {} is {}, not completed",
                run.id,
                run.state.as_str()
            )));
        }
        check_branch(repo_path, &run.run_branch).await?;
        check_branch(repo_path, &run.base_branch).await?;
        self.client.check_auth(repo_path).await?;
        let refspec = format!("refs/heads/{0}:refs/heads/{0}", run.run_branch);
        push(&Git::at(repo_path), &refspec, true).await?;

        let title = run.title.clone();
        let body = render_pr_body(summary);
        let pr = if let Some(mut pr) = self.client.find_open_pr(repo_path, &run.run_branch).await? {
            self.client
                .update_pr_body(repo_path, pr.number, &title, &body)
                .await?;
            pr.title = title;
            pr
        } else {
            let req = CreatePrRequest {
                head_branch: run.run_branch.clone(),
                base_branch: run.base_branch.clone(),
                title,
                body,
                draft,
            };
            self.client.create_pr(repo_path, &req).await?
        };
        Ok(pr)
    }

    /// Lands the run of a `RunCompleted` event when its repo has GitHub enabled; `Ok(None)` for
    /// every other event or repo. The event's waived gates and head are authoritative: the run
    /// branch must still point at `head_sha`.
    pub async fn handle_domain_event(
        &self,
        event: &DomainEvent,
        summary: &RunPrSummary,
        draft: bool,
    ) -> Result<Option<PullRequestInfo>, GithubError> {
        let DomainEvent::RunCompleted {
            run_id,
            repo_id,
            head_sha,
            waived_gates,
        } = event
        else {
            return Ok(None);
        };
        let repo = self
            .hub
            .get_repo(repo_id)
            .await?
            .ok_or_else(|| GithubError::InvalidState(format!("unknown repo {repo_id}")))?;
        if !repo.github_enabled {
            return Ok(None);
        }
        let run = self
            .hub
            .get_run(run_id)
            .await?
            .ok_or_else(|| GithubError::InvalidState(format!("unknown run {run_id}")))?;
        let repo_path = PathBuf::from(&repo.path);
        let tip = swarm_git::tree::rev_parse(&repo_path, &format!("refs/heads/{}", run.run_branch))
            .await?;
        if &tip != head_sha {
            return Err(GithubError::InvalidState(format!(
                "{} is at {tip}, but run {run_id} completed at {head_sha}",
                run.run_branch
            )));
        }
        let mut summary = summary.clone();
        summary.waived_gates.clone_from(waived_gates);
        self.land_run_as_pr(&repo_path, &run, &summary, draft)
            .await
            .map(Some)
    }
}

pub(crate) fn now_utc() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}
